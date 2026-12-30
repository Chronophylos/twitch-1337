//! Standalone dashboard runner — `dev-login` only.
//!
//! Spins up the web crate against a shared dev-data dir without going
//! near IRC, the OAuth callback, or a real Helix client. Lets a parallel
//! dashboard run from a worktree on a non-conflicting port (default
//! 8761) while the full bot keeps running on 8760 from the main
//! checkout.
//!
//! Env knobs:
//!   - `BIND_ADDR`  default `127.0.0.1:8761`
//!   - `DATA_DIR`   default `./dev-data`
//!   - `CHANNEL`    default `devchannel`  (cosmetic, login/denied copy only)
//!
//! Pages the running bot fills show dev-data where the bot left data there
//! (`leaderboard.ron` with `hall_of_shame.ron` and `leaderboard_seasons.ron`,
//! `feedback.ron`, a non-empty `emotes.db`) and
//! [`twitch_1337_web::fixtures`] otherwise; flights, `/aurora`
//! and `/commands` are always fixtures. Fixture stores live in a temp dir, never in dev-data.
//!
//! Caveat: The ping actor and `MemoryStore` use atomic tmp+rename to
//! persist, so two processes against the same dir will not corrupt each
//! other's writes — but a last-writer-wins race is real. Don't run this
//! against the same dev-data the production bot is actively writing to
//! unless you're aware of that.
//!
//! OAuth client-id, public_url, and the session secret are fixed test
//! values (`WebState::for_tests`): dev-login bypasses the OAuth callback
//! entirely, so nothing here performs a real OAuth round-trip.
//!
//! Note: the fixture's fixed signed-cookie key (`0x42…` bytes) replaces the
//! previously derived one, so existing dev browser cookies are invalidated
//! once across this change but remain stable across restarts. `state.oauth`
//! redirects to the fixed `https://test.invalid` base (dev-login bypasses
//! OAuth), while `state.config.public_url` reports the real bind addr.

use std::collections::HashMap;
use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::{HeaderValue, header};
use eyre::{Result, WrapErr as _};
use tokio::sync::mpsc;
use tower_http::set_header::SetResponseHeaderLayer;
use twitch_1337_core::aviation::tracker::TrackerCommand;
use twitch_1337_core::emote_tracker::{DB_FILENAME, EmoteTrackerHandle};
use twitch_1337_core::feedback::{self, FeedbackHub};
use twitch_1337_core::{install_crypto_provider, install_tracing, lifecycle::Lifecycle};
use twitch_1337_web::clock::SystemClock;
use twitch_1337_web::dev::{DEV_CSRF, DEV_SID, DEV_USER_ID, StubHelix, dev_new_session};
use twitch_1337_web::fixtures;
use twitch_1337_web::state::{WebState, WebTestConfig};
use twitch_1337_web::{CONTENT_SECURITY_POLICY, bind, build_router, serve_app};

#[tokio::main]
async fn main() -> Result<()> {
    let log_ring = install_tracing().log_ring();
    install_crypto_provider();

    let bind_addr: SocketAddr = env::var("BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8761".to_owned())
        .parse()
        .wrap_err("parse BIND_ADDR")?;
    let data_dir: PathBuf = env::var_os("DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./dev-data"));
    let channel = env::var("CHANNEL").unwrap_or_else(|_| "devchannel".to_owned());

    tracing::warn!(
        target: "twitch_1337_web",
        ?bind_addr, ?data_dir, channel = %channel,
        "web-dev starting (StubHelix, /_dev/login, no IRC) — DO NOT EXPOSE",
    );

    let mut state = WebState::for_tests(WebTestConfig {
        helix: Arc::new(StubHelix),
        // Failing lookup: a legacy pings.ron stops web-dev instead of being
        // migrated to made-up ids in the shared dev-data.
        users: Arc::new(StubHelix),
        clock: Arc::new(SystemClock),
        ping_dir: data_dir.clone(),
        memory_dir: data_dir.clone(),
        settings_dir: data_dir.clone(),
        owner: Some(DEV_USER_ID.to_owned()),
        irc_connected: true,
        channel: channel.clone(),
        bind_addr: bind_addr.to_string(),
        public_url: format!("http://{bind_addr}"),
    })
    .await?;
    // Feed the dashboard `/logs` page from this process's real subscriber.
    state.log_ring = log_ring;
    // Fixture stores; the dir is deleted when web-dev exits.
    let scratch = tempfile::tempdir().wrap_err("fixture temp dir")?;
    let flight_snapshots = fill_bot_fed_pages(&mut state, &data_dir, scratch.path()).await?;

    // Inject the fixed dev session (bootstrap owner via DEV_USER_ID above so
    // the role-recheck gate admits it). Stored in the session table, not
    // settings.ron, because owner is bootstrap-only.
    state
        .sessions
        .insert_with_id(DEV_SID, DEV_CSRF, dev_new_session());

    let listener = bind(bind_addr).await?;
    let lifecycle = Lifecycle::new();
    // The restart button stops web-dev; nothing restarts it outside Docker.
    state.lifecycle = lifecycle.clone();

    let mut app = build_router(state);
    let livereload = tower_livereload::LiveReloadLayer::new();
    let reloader = livereload.reloader();
    let csp = HeaderValue::from_str(&dev_csp().await?).wrap_err("dev CSP header")?;
    app = app
        .layer(livereload)
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            csp,
        ));
    install_asset_watcher(reloader);

    let mut serving = Box::pin(serve_app(listener, app, lifecycle.clone()));
    let mut flights = std::pin::pin!(fixtures::answer_flight_snapshots(flight_snapshots));
    tokio::select! {
        result = &mut serving => result,
        // Ends only when the router's `tracker_tx` drops, i.e. never first.
        () = &mut flights => serving.await,
        signal = tokio::signal::ctrl_c() => {
            signal.wrap_err("register Ctrl-C handler for web-dev")?;
            lifecycle.request_graceful_stop();
            serving.await
        }
    }
}

/// Fills the pages the running bot would feed (see the module docs) and
/// returns the receiver the flights page's snapshots go to.
async fn fill_bot_fed_pages(
    state: &mut WebState,
    data_dir: &Path,
    scratch: &Path,
) -> Result<mpsc::Receiver<TrackerCommand>> {
    fixtures::fill_commands_page(state);

    let leaderboard = twitch_1337_core::load_leaderboard(data_dir)?;
    let seasons = twitch_1337_core::load_leaderboard_seasons(data_dir)?;
    // Right after a season ends, the leaderboard is empty but not missing.
    if leaderboard.is_empty() && seasons.is_empty() {
        fixtures::seed_leaderboard(state).await;
    } else {
        *state.leaderboard.write().await = leaderboard;
        *state.hall_of_shame.write().await = twitch_1337_core::load_hall_of_shame(data_dir)?;
        *state.leaderboard_seasons.write().await = seasons;
    }

    if !data_dir.join(feedback::FILENAME).exists() {
        state.feedback = FeedbackHub::open(scratch, None, state.settings.clone())
            .await
            .wrap_err("open fixture feedback inbox")?;
        fixtures::seed_feedback(state).await;
    }
    fixtures::seed_proactive(state);

    let dev_db = data_dir.join(DB_FILENAME);
    let tracker = if std::fs::metadata(&dev_db).is_ok_and(|m| m.len() > 0) {
        EmoteTrackerHandle::open(&dev_db).wrap_err("open dev-data emote tracker")?
    } else {
        let tracker = EmoteTrackerHandle::open(&scratch.join(DB_FILENAME))
            .wrap_err("open fixture emote tracker")?;
        fixtures::seed_emote_tracker(&tracker).await?;
        tracker
    };
    state.emote_tracker = Some(Arc::new(tracker));

    fixtures::seed_volanta(state, scratch);

    let (tx, rx) = mpsc::channel(8);
    state.tracker_tx = Some(Arc::new(tx));
    Ok(rx)
}

/// The production CSP plus the hash of the inline script tower-livereload
/// injects, so dev pages run under the same strict policy and still reload.
/// The script is read back from the layer itself, so a tower-livereload
/// bump can't leave a stale hash behind.
async fn dev_csp() -> Result<String> {
    use axum::body::{Body, to_bytes};
    use axum::response::Html;
    use base64::Engine as _;
    use sha2::Digest as _;
    use tower::ServiceExt as _;

    let probe = axum::Router::new()
        .route(
            "/",
            axum::routing::get(|| async { Html("<html><head></head><body></body></html>") }),
        )
        .layer(tower_livereload::LiveReloadLayer::new());
    let res = probe
        .oneshot(axum::http::Request::new(Body::empty()))
        .await?;
    let html = to_bytes(res.into_body(), usize::MAX).await?;
    let html = std::str::from_utf8(&html)?;
    let script = html
        .split_once("<script")
        .and_then(|(_, rest)| rest.split_once('>'))
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .map(|(script, _)| script)
        .ok_or_else(|| eyre::eyre!("tower-livereload injected no script"))?;
    let hash = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(script));
    Ok(CONTENT_SECURITY_POLICY.replacen(
        "script-src 'self'",
        &format!("script-src 'self' 'sha256-{hash}'"),
        1,
    ))
}

/// Watch `assets/` + `templates/` and ping the livereload SSE on
/// change. The debouncer owns its internal worker thread; we `Box::leak`
/// it because dropping the debouncer stops the watch — leaking is the
/// honest signal that this lives for the program lifetime.
///
/// notify's inotify backend also reports `OPEN`, and debug-build rust-embed
/// reads every asset from disk per request, so a bare "any event" reload
/// would reload the page each time it loads. Only an mtime change (or a
/// file appearing/disappearing) counts as a change.
fn install_asset_watcher(reloader: tower_livereload::Reloader) {
    use notify_debouncer_mini::{
        DebounceEventResult, DebouncedEventBatch, new_debouncer, notify::RecursiveMode,
    };

    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dirs = ["assets", "templates"].map(|sub| crate_dir.join(sub));
    let mut mtimes = HashMap::new();
    for dir in &dirs {
        record_mtimes(dir, &mut mtimes);
    }
    let mut debouncer = match new_debouncer(
        Duration::from_millis(200),
        move |res: DebounceEventResult| {
            let events = match res {
                Ok(DebouncedEventBatch::Events(events)) => events,
                // Rescan (and any future variant): events were missed, so any
                // file may have changed.
                Ok(_) => return reloader.reload(),
                Err(_) => return,
            };
            let mut changed = false;
            for event in events {
                let mtime = mtime_of(&event.path);
                changed |= mtimes.insert(event.path, mtime) != Some(mtime);
            }
            if changed {
                reloader.reload();
            }
        },
    ) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(target: "twitch_1337_web", error = ?e, "livereload watcher init failed");
            return;
        }
    };
    for path in dirs {
        if let Err(e) = debouncer.watcher().watch(&path, RecursiveMode::Recursive) {
            tracing::warn!(target: "twitch_1337_web", ?path, error = ?e, "livereload watch failed");
        }
    }
    Box::leak(Box::new(debouncer));
}

fn mtime_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Baseline for the watcher, so the first read of each file is not a change.
fn record_mtimes(dir: &Path, out: &mut HashMap<PathBuf, Option<SystemTime>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            record_mtimes(&path, out);
        } else {
            out.insert(path.clone(), mtime_of(&path));
        }
    }
}
