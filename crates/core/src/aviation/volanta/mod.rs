//! Volanta pilot tracking: an owner-managed watchlist of Volanta (flight-sim
//! tracker) pilots. `!vol` shows who is flying; `!vol track <user>` opts one
//! pilot's current or next flight into chat announcements, and so does the
//! dashboard's `/flights` page under the same rules.
//!
//! One handler task polls the live feed. The [`VolantaHub`] holds the
//! persisted tracks plus the last feed snapshot, shared with the command and
//! the page, so both answer from memory and never call Volanta themselves.
//!
//! The API is keyless, so there is no config.toml section; every `volanta.*`
//! setting applies live, and disabled or an empty watchlist means no
//! requests at all. One poll fetches the whole live feed
//! (`Flights/Volanta/Slim`, ~500 KB gzipped) because it is the only
//! anonymous source of an active flight. Usernames resolve to Volanta user
//! ids from the feed or `Profiles/{name}` (at most hourly per unknown name);
//! ids are cached in `$DATA_DIR/volanta.ron`, so a renamed pilot keeps
//! matching. A watchlisted pilot is silent until `!vol track` opts them in.
//!
//! A full-stop touchdown is two on-ground polls under 40 kt, so a
//! touch-and-go never counts. No landing event yet means one retry after
//! 60 s, then the landing goes out unrated; if the feed missed the
//! touchdown, completion posts the rated landing plus the arrival. Lines
//! name the flight number, else the callsign. A 429 pauses all requests for
//! `Retry-After`. Volanta has resisted scraping before: expect breakage and
//! keep everything fail-soft.
//!
//! Every rated landing is kept in `$DATA_DIR/landings.ron`, once per
//! touchdown even if the flight is tracked again. Unrated ones are not stored.

pub mod client;
pub mod rating;
pub mod state;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use tracing::{Instrument as _, debug, info, info_span, warn};

use self::client::{LiveFlight, VolantaClient, VolantaError};
use self::state::{Detail, Event, Landing, Progress, Track, VolantaState};
use crate::lifecycle::Lifecycle;
use crate::settings::{SettingsHandle, VolantaSettings};

pub const FILENAME: &str = "volanta.ron";
const LANDINGS_FILENAME: &str = "landings.ron";

/// Fallback wake; a settings save wakes the loop at once.
const TICK: Duration = Duration::from_secs(15);
/// Unresolved usernames are looked up via `Profiles/{name}` at most this often.
const RESOLVE_RETRY: SignedDuration = SignedDuration::from_hours(1);

/// Tracks and the last feed snapshot, shared by the poller, `!vol` and `/flights`.
pub struct VolantaHub {
    inner: tokio::sync::Mutex<Inner>,
    data_dir: PathBuf,
}

#[derive(Default)]
struct Inner {
    state: VolantaState,
    /// Live flights of watchlisted pilots, by user id, from the last poll.
    live: HashMap<String, LiveFlight>,
    /// When `live` was taken; `None` before the first successful poll.
    live_at: Option<Timestamp>,
    /// Every rated landing, oldest first.
    landings: Vec<Landing>,
    /// The last write of `landings` failed, so the file lacks some.
    landings_unsaved: bool,
}

/// What `!vol <user>` reports.
#[derive(Debug, Clone, PartialEq)]
pub enum PilotStatus {
    /// No poll has succeeded yet.
    NoData,
    /// The username has not been resolved to a Volanta user.
    Unresolved,
    Flying(Box<LiveFlight>),
    /// A tracked flight that left the feed but has not ended.
    NoSignal {
        minutes: i64,
    },
    NotFlying,
}

/// One watchlisted pilot on the dashboard.
#[derive(Debug, Clone, PartialEq)]
pub struct PilotView {
    /// As spelled on the watchlist.
    pub name: String,
    pub status: PilotStatus,
    pub track: Option<Track>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TrackOutcome {
    /// Following the flight in progress.
    Tracking(Box<LiveFlight>),
    /// Armed for the pilot's next flight.
    Armed,
    AlreadyTracked {
        by: String,
    },
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UntrackOutcome {
    Removed,
    NotTracked,
    NotAllowed { by: String },
    Unresolved,
}

impl Inner {
    fn status(&self, name: &str, now: Timestamp) -> PilotStatus {
        let Some(id) = self.state.ids.get(&name.to_ascii_lowercase()) else {
            return PilotStatus::Unresolved;
        };
        if self.live_at.is_none() {
            return PilotStatus::NoData;
        }
        if let Some(flight) = self.live.get(id) {
            return PilotStatus::Flying(Box::new(flight.clone()));
        }
        match self
            .state
            .tracks
            .get(id)
            .and_then(|t| t.flight.as_ref())
            .and_then(|p| p.missing_since)
        {
            Some(since) => PilotStatus::NoSignal {
                minutes: (now - since).as_mins().max(0),
            },
            None => PilotStatus::NotFlying,
        }
    }
}

impl VolantaHub {
    /// Load the tracks and landings. A missing or damaged `volanta.ron` starts
    /// empty: losing tracks costs announcements, not correctness. A damaged
    /// `landings.ron` is an error, because nobody could recreate the landings.
    pub fn load(data_dir: &Path) -> eyre::Result<Self> {
        let landings = crate::util::persist::load_or_refuse(&data_dir.join(LANDINGS_FILENAME))?
            .unwrap_or_default();
        let state =
            crate::util::persist::load_or_set_aside(&data_dir.join(FILENAME))?.unwrap_or_default();
        Ok(Self {
            inner: tokio::sync::Mutex::new(Inner {
                state,
                landings,
                ..Inner::default()
            }),
            data_dir: data_dir.to_owned(),
        })
    }

    /// Persist atomically. A failed write is logged and marks the state
    /// `unsaved`, so the handler's next wake rewrites the file. Marked before
    /// the write too: a dashboard request can be dropped in the middle of it.
    async fn save(&self, state: &mut VolantaState) {
        let path = self.data_dir.join(FILENAME);
        state.unsaved = true;
        let saved = crate::util::persist::atomic_save_ron_async(state, &path).await;
        state.unsaved = saved.is_err();
        if let Err(error) = saved {
            crate::log_handled!(warn, error, "Failed to save volanta.ron");
        }
    }

    /// Store a rated landing unless it already is: tracking a landed flight
    /// again, or a crash before `volanta.ron` was saved, rates it twice.
    async fn record_landing(&self, inner: &mut Inner, landing: &Landing) {
        let known = inner.landings.iter().any(|l| {
            l.flight_id == landing.flight_id && l.rating.touchdown_at == landing.rating.touchdown_at
        });
        if !known {
            inner.landings.push(landing.clone());
            self.save_landings(inner).await;
        }
    }

    /// Persist atomically. After a failed write the handler retries on every
    /// wake, so only the first failure is logged.
    async fn save_landings(&self, inner: &mut Inner) {
        let path = self.data_dir.join(LANDINGS_FILENAME);
        let saved = crate::util::persist::atomic_save_ron_async(&inner.landings, &path).await;
        let was_unsaved = std::mem::replace(&mut inner.landings_unsaved, saved.is_err());
        if let Err(error) = saved
            && !was_unsaved
        {
            crate::log_handled!(error, error, "Failed to save landings.ron; retrying");
        }
    }

    /// Watchlisted pilots flying now, in watchlist order, as
    /// `(display name, flight)`. `None` before the first successful poll.
    pub async fn flying(&self, pilots: &[String]) -> Option<Vec<(String, LiveFlight)>> {
        let inner = self.inner.lock().await;
        inner.live_at?;
        Some(
            pilots
                .iter()
                .filter_map(|name| {
                    let id = inner.state.ids.get(&name.to_ascii_lowercase())?;
                    let flight = inner.live.get(id)?;
                    let shown = flight
                        .network_user_name
                        .clone()
                        .unwrap_or_else(|| name.clone());
                    Some((shown, flight.clone()))
                })
                .collect(),
        )
    }

    pub async fn status(&self, name: &str, now: Timestamp) -> PilotStatus {
        self.inner.lock().await.status(name, now)
    }

    /// Every pilot of the watchlist, in its order.
    pub async fn pilots(&self, pilots: &[String], now: Timestamp) -> Vec<PilotView> {
        let inner = self.inner.lock().await;
        pilots
            .iter()
            .map(|name| PilotView {
                name: name.clone(),
                status: inner.status(name, now),
                track: inner
                    .state
                    .ids
                    .get(&name.to_ascii_lowercase())
                    .and_then(|id| inner.state.tracks.get(id))
                    .cloned(),
            })
            .collect()
    }

    /// Track `name`'s current flight, or arm their next one.
    pub async fn track(
        &self,
        name: &str,
        requested_by: &str,
        requested_by_id: &str,
        now: Timestamp,
    ) -> TrackOutcome {
        let mut inner = self.inner.lock().await;
        let Some(id) = inner.state.ids.get(&name.to_ascii_lowercase()).cloned() else {
            return TrackOutcome::Unresolved;
        };
        if let Some(existing) = inner.state.tracks.get(&id) {
            return TrackOutcome::AlreadyTracked {
                by: existing.requested_by.clone(),
            };
        }
        let live = inner.live.get(&id).cloned();
        let pilot = live
            .as_ref()
            .and_then(|f| f.network_user_name.clone())
            .unwrap_or_else(|| name.to_owned());
        inner.state.tracks.insert(
            id,
            Track {
                pilot,
                requested_by: requested_by.to_owned(),
                requested_by_id: Some(requested_by_id.to_owned()),
                tracked_at: now,
                flight: live.as_ref().map(|f| Progress::from_sample(f, now)),
            },
        );
        self.save(&mut inner.state).await;
        live.map_or(TrackOutcome::Armed, |f| TrackOutcome::Tracking(Box::new(f)))
    }

    /// Stop tracking `name`. Allowed for whoever tracked it, or a moderator.
    pub async fn untrack(
        &self,
        name: &str,
        requester: &str,
        requester_id: &str,
        is_mod: bool,
    ) -> UntrackOutcome {
        let mut inner = self.inner.lock().await;
        let Some(id) = inner.state.ids.get(&name.to_ascii_lowercase()).cloned() else {
            return UntrackOutcome::Unresolved;
        };
        let Some(track) = inner.state.tracks.get(&id) else {
            return UntrackOutcome::NotTracked;
        };
        if !is_mod && !track.is_owner(requester, requester_id) {
            return UntrackOutcome::NotAllowed {
                by: track.requested_by.clone(),
            };
        }
        inner.state.tracks.remove(&id);
        self.save(&mut inner.state).await;
        UntrackOutcome::Removed
    }

    /// A hub with this state and these live flights, by user id; `live` is
    /// `None` before the first poll.
    #[cfg(any(test, feature = "testing"))]
    pub fn for_tests(
        data_dir: &Path,
        state: VolantaState,
        live: Option<HashMap<String, LiveFlight>>,
        now: Timestamp,
    ) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(Inner {
                state,
                live_at: live.is_some().then_some(now),
                live: live.unwrap_or_default(),
                ..Inner::default()
            }),
            data_dir: data_dir.to_owned(),
        }
    }

    async fn any_live(&self) -> bool {
        !self.inner.lock().await.live.is_empty()
    }

    /// Forget the snapshot while polling is off, so `!vol` doesn't serve
    /// stale positions as current.
    async fn clear_live(&self) {
        let mut inner = self.inner.lock().await;
        inner.live.clear();
        inner.live_at = None;
    }
}

/// Poll the Volanta live feed and announce tracked flights.
///
/// Every failure skips the tick; the next poll is the retry. One `warn` per
/// outage and `info` on recovery. A 429 stops all requests until its
/// `Retry-After` has passed.
pub async fn run_volanta_handler<T, L>(
    sender: Arc<crate::twitch::ChatSender<T, L>>,
    channel: String,
    settings: SettingsHandle,
    hub: Arc<VolantaHub>,
    client: VolantaClient,
    clock: Arc<dyn crate::util::clock::Clock>,
    lifecycle: Lifecycle,
) where
    T: twitch_irc::transport::Transport,
    L: twitch_irc::login::LoginCredentials,
{
    let mut poller = Poller::new(clock.clone());
    let mut changes = settings.subscribe();
    info!("Volanta handler started");

    loop {
        tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return,
            _ = tokio::time::sleep(TICK) => {}
            _ = changes.next() => {}
        }
        // Not left to the poll: that is skipped while Volanta is disabled, rate
        // limited or down.
        {
            let mut inner = hub.inner.lock().await;
            if inner.state.unsaved {
                hub.save(&mut inner.state).await;
            }
            if inner.landings_unsaved {
                hub.save_landings(&mut inner).await;
            }
        }
        let cfg = settings.load().volanta.clone();
        if !cfg.enabled || cfg.pilots.is_empty() {
            hub.clear_live().await;
            continue;
        }
        let now = clock.now_utc();
        if !poller.due(&cfg, hub.any_live().await, now) {
            continue;
        }
        poller.last_poll = Some(now);

        let lines = async { poller.poll(&client, &hub, &cfg, now, &lifecycle).await }
            .instrument(info_span!(parent: None, "volanta.poll"))
            .await;
        let Some(lines) = lines else { return };
        for line in lines {
            sender.say(channel.clone(), line).await;
        }
    }
}

fn secs(s: u64) -> i64 {
    i64::try_from(s).unwrap_or(i64::MAX)
}

/// Which kind of request an outage belongs to; each one recovers on its own,
/// so a failing detail fetch isn't "recovered" by every successful feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Endpoint {
    Feed,
    Profile,
    Detail,
}

impl Endpoint {
    fn as_str(self) -> &'static str {
        match self {
            Self::Feed => "feed",
            Self::Profile => "profile",
            Self::Detail => "flight",
        }
    }
}

/// Per-task polling memory that is not worth persisting.
struct Poller {
    /// Read when a 429 arrives: the back-off runs from the response, not
    /// from the start of a poll that may have made several slow requests.
    clock: Arc<dyn crate::util::clock::Clock>,
    last_poll: Option<Timestamp>,
    /// No request at all before this (a 429's `Retry-After`).
    blocked_until: Option<Timestamp>,
    /// Endpoints in an outage whose `warn` was already logged.
    failing: HashSet<Endpoint>,
    /// Last `Profiles/{name}` attempt per lowercased unresolved username.
    resolve_attempts: HashMap<String, Timestamp>,
    /// Lowercased usernames already reported as unknown.
    unknown_warned: HashSet<String>,
    /// User ids whose feed username no longer matches the watchlist entry
    /// (logged once).
    renamed: HashSet<String>,
}

/// Why a poll fetches `Flights/{id}`.
#[derive(Debug, Clone, Copy)]
enum Fetch {
    /// The flight left the feed: completed, ended, or silent.
    Settle,
    /// A touchdown in the feed is due to be rated.
    Landing,
}

/// Await `fut` unless the lifecycle is cancelled first.
async fn or_cancel<F: Future>(lifecycle: &Lifecycle, fut: F) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = lifecycle.wait_for_cancellation() => None,
        out = fut => Some(out),
    }
}

impl Poller {
    fn new(clock: Arc<dyn crate::util::clock::Clock>) -> Self {
        Self {
            clock,
            last_poll: None,
            blocked_until: None,
            failing: HashSet::new(),
            resolve_attempts: HashMap::new(),
            unknown_warned: HashSet::new(),
            renamed: HashSet::new(),
        }
    }

    /// Whether to poll now: not while a 429 back-off runs, and only once
    /// the active (a watchlisted pilot is flying) or idle interval passed.
    fn due(&self, cfg: &VolantaSettings, any_live: bool, now: Timestamp) -> bool {
        if self.blocked(now) {
            return false;
        }
        let interval = if any_live {
            cfg.poll_active_secs
        } else {
            cfg.poll_idle_secs
        };
        self.last_poll
            .is_none_or(|last| now - last >= SignedDuration::from_secs(secs(interval)))
    }

    /// One poll. Returns the chat lines to post, or `None` when cancelled.
    async fn poll(
        &mut self,
        client: &VolantaClient,
        hub: &VolantaHub,
        cfg: &VolantaSettings,
        now: Timestamp,
        lifecycle: &Lifecycle,
    ) -> Option<Vec<String>> {
        let feed = match or_cancel(lifecycle, client.live_feed()).await? {
            Ok(feed) => feed,
            Err(error) => {
                self.failed(Endpoint::Feed, error);
                return Some(Vec::new());
            }
        };
        self.succeeded(Endpoint::Feed);

        self.resolve_from_feed(hub, cfg, &feed).await;
        self.resolve_by_profile(client, hub, cfg, now, lifecycle)
            .await?;

        // Lock only around the pure transitions; never across a request.
        let (watched, step) = {
            let mut inner = hub.inner.lock().await;
            let watched: Vec<String> = cfg
                .pilots
                .iter()
                .filter_map(|n| inner.state.ids.get(&n.to_ascii_lowercase()).cloned())
                .collect();
            let mut live = HashMap::new();
            for flight in feed {
                if let Some(id) = flight.network_user_id.clone()
                    && watched.contains(&id)
                {
                    live.entry(id).or_insert(flight);
                }
            }
            for (id, flight) in &live {
                let listed = inner
                    .state
                    .ids
                    .iter()
                    .find(|(_, v)| *v == id)
                    .map(|(k, _)| k);
                if let (Some(listed), Some(name)) = (listed, &flight.network_user_name)
                    && !listed.eq_ignore_ascii_case(name)
                    && self.renamed.insert(id.clone())
                {
                    info!(listed = %listed, now_called = %name, "Volanta pilot renamed; update the watchlist entry");
                }
            }
            let step = inner.state.apply_feed(&live, &watched, now);
            inner.live = live;
            inner.live_at = Some(now);
            (watched, step)
        };
        debug!(watched = watched.len(), "Volanta feed polled");

        let mut events = step.events;
        let mut dirty = step.dirty;
        // Flights that left the feed settle; touchdowns get rated. Both need
        // `Flights/{id}`, and a 429 anywhere stops every further request.
        let fetches = step
            .need_detail
            .into_iter()
            .map(|(u, f)| (Fetch::Settle, u, f))
            .chain(
                step.need_landing
                    .into_iter()
                    .map(|(u, f)| (Fetch::Landing, u, f)),
            );
        for (purpose, user_id, flight_id) in fetches {
            if self.blocked(now) {
                break;
            }
            let fetched = match or_cancel(lifecycle, client.flight(&flight_id)).await? {
                Ok(detail) => {
                    self.succeeded(Endpoint::Detail);
                    Some(detail)
                }
                Err(error) => {
                    let limited = matches!(error, VolantaError::RateLimited(_));
                    self.failed(Endpoint::Detail, error);
                    if limited {
                        break;
                    }
                    None
                }
            };
            let detail = match &fetched {
                Some(Some(d)) => Detail::Found(d),
                Some(None) => Detail::Gone,
                None => Detail::Unavailable,
            };
            let mut inner = hub.inner.lock().await;
            let (event, changed) = match purpose {
                Fetch::Settle => inner.state.apply_detail(&user_id, &flight_id, detail, now),
                Fetch::Landing => inner.state.apply_landing(&user_id, &flight_id, detail, now),
            };
            // Before `volanta.ron` marks the flight landed: a crash in between
            // rates the landing again instead of losing it.
            if let Some(Event::Landed {
                landing: Some(landing),
                ..
            }) = &event
            {
                hub.record_landing(&mut inner, landing).await;
            }
            events.extend(event);
            dirty |= changed;
        }

        // Persist before announcing: a crash between the two loses an
        // announcement rather than repeating it. Saved under the lock so a
        // concurrent `!vol track` write can't be overtaken by this snapshot.
        if dirty {
            let mut inner = hub.inner.lock().await;
            hub.save(&mut inner.state).await;
        }
        Some(events.iter().map(state::render).collect())
    }

    /// Watchlisted names found in the feed resolve for free.
    async fn resolve_from_feed(
        &mut self,
        hub: &VolantaHub,
        cfg: &VolantaSettings,
        feed: &[LiveFlight],
    ) {
        let mut inner = hub.inner.lock().await;
        let mut changed = false;
        for name in &cfg.pilots {
            let key = name.to_ascii_lowercase();
            if inner.state.ids.contains_key(&key) {
                continue;
            }
            let hit = feed.iter().find(|f| {
                f.network_user_name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            });
            if let Some(id) = hit.and_then(|f| f.network_user_id.clone()) {
                inner.state.ids.insert(key.clone(), id);
                self.resolve_attempts.remove(&key);
                self.unknown_warned.remove(&key);
                changed = true;
            }
        }
        if changed {
            hub.save(&mut inner.state).await;
        }
    }

    /// Look up still-unresolved names via `Profiles/{name}`, each at most
    /// hourly. `None` when cancelled.
    async fn resolve_by_profile(
        &mut self,
        client: &VolantaClient,
        hub: &VolantaHub,
        cfg: &VolantaSettings,
        now: Timestamp,
        lifecycle: &Lifecycle,
    ) -> Option<()> {
        let pending: Vec<String> = {
            let inner = hub.inner.lock().await;
            cfg.pilots
                .iter()
                .filter(|n| !inner.state.ids.contains_key(&n.to_ascii_lowercase()))
                .cloned()
                .collect()
        };
        for name in pending {
            if self.blocked(now) {
                return Some(());
            }
            let key = name.to_ascii_lowercase();
            if self
                .resolve_attempts
                .get(&key)
                .is_some_and(|at| now - *at < RESOLVE_RETRY)
            {
                continue;
            }
            self.resolve_attempts.insert(key.clone(), now);
            match or_cancel(lifecycle, client.user_id(&name)).await? {
                Ok(Some(id)) => {
                    self.succeeded(Endpoint::Profile);
                    self.unknown_warned.remove(&key);
                    let mut inner = hub.inner.lock().await;
                    inner.state.ids.insert(key, id);
                    hub.save(&mut inner.state).await;
                }
                Ok(None) => {
                    self.succeeded(Endpoint::Profile);
                    if self.unknown_warned.insert(key) {
                        warn!(pilot = %name, "Volanta username not found; check the watchlist");
                    }
                }
                Err(error) => {
                    self.failed(Endpoint::Profile, error);
                    return Some(());
                }
            }
        }
        Some(())
    }

    fn blocked(&self, now: Timestamp) -> bool {
        self.blocked_until.is_some_and(|until| now < until)
    }

    fn succeeded(&mut self, endpoint: Endpoint) {
        if self.failing.remove(&endpoint) {
            info!(endpoint = endpoint.as_str(), "Volanta requests recovered");
        }
    }

    fn failed(&mut self, endpoint: Endpoint, error: VolantaError) {
        let new_outage = self.failing.insert(endpoint);
        if let VolantaError::RateLimited(wait) = &error {
            let wait = SignedDuration::try_from(*wait).unwrap_or(SignedDuration::MAX);
            let until = self
                .clock
                .now_utc()
                .checked_add(wait)
                .unwrap_or(Timestamp::MAX);
            self.blocked_until = Some(until);
            if new_outage {
                warn!(
                    endpoint = endpoint.as_str(),
                    retry_after_secs = wait.as_secs(),
                    "Volanta rate limited; pausing all requests"
                );
            } else {
                debug!(endpoint = endpoint.as_str(), "Volanta still rate limited");
            }
            return;
        }
        if new_outage {
            crate::log_handled!(
                warn,
                error,
                endpoint = endpoint.as_str(),
                "Volanta request failed; skipping until it recovers"
            );
        } else {
            debug!(
                endpoint = endpoint.as_str(),
                ?error,
                "Volanta still failing"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn at(mins: i64) -> Timestamp {
        "2026-11-24T12:00:00Z".parse::<Timestamp>().unwrap() + SignedDuration::from_mins(mins)
    }

    struct Fixed(Timestamp);

    #[async_trait::async_trait]
    impl crate::util::clock::Clock for Fixed {
        fn now_utc(&self) -> Timestamp {
            self.0
        }

        async fn sleep_until(&self, _target: Timestamp) {}
    }

    fn fixed(now: Timestamp) -> Arc<dyn crate::util::clock::Clock> {
        Arc::new(Fixed(now))
    }

    fn cfg(pilots: &[&str]) -> VolantaSettings {
        VolantaSettings {
            enabled: true,
            pilots: pilots.iter().map(|p| (*p).to_owned()).collect(),
            ..VolantaSettings::default()
        }
    }

    /// A feed entry; on the ground means taxi speed.
    fn flight_json(id: &str, user_id: &str, name: &str, on_ground: bool) -> serde_json::Value {
        let ground_speed = if on_ground { 10 } else { 100 };
        json!({
            "id": id, "networkUserId": user_id, "networkUserName": name,
            "callsign": "VLG8VJ", "flightNumber": "VY1179",
            "originIcao": "EDLP", "destinationIcao": "EDDG",
            "aircraftIcao": "C172", "aircraftRegistration": "D-EABC",
            "unknownField": 1,
            "position": {"altitude": 3000, "groundSpeed": ground_speed,
                         "onGround": on_ground, "time": "2026-11-24T12:00:00Z"}
        })
    }

    /// `Flights/f1` as Volanta returns it: state, arrival data, and an event
    /// list mixing sim-rate toggles, state changes and touchdowns. Only
    /// answers without the position track, which outgrows the body cap on
    /// long flights.
    async fn flight_detail(server: &MockServer, state: &str) {
        Mock::given(method("GET"))
            .and(path("/api/v1/Flights/f1"))
            .and(query_param("includePositions", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "state": state, "destinationIcao": "EDDG", "landingRate": -98.0,
                "distanceFlownInNauticalMiles": 60.2,
                "actualRealTimeOffBlocksTime": "2026-11-24T12:00:00",
                "actualRealTimeOnBlocksTime": "2026-11-24T13:05:00",
                "events": [
                    {"rate": 1, "time": "2026-11-24T12:00:01", "id": "e1"},
                    {"state": false, "pitch": 14.8, "roll": 1.7, "groundSpeed": 141.0,
                     "heading": 235.3, "altitudeAgl": 358.0, "altitudeAmsl": 1010,
                     "time": "2026-11-24T12:05:00", "id": "e2"},
                    {"landingRate": -98.2, "gForce": 1.08, "pitch": 2.7, "roll": -0.3,
                     "groundSpeed": 89.8, "heading": 251.3, "windHeading": 236.5,
                     "windSpeed": 12.0, "isHidden": false,
                     "time": "2026-11-24T13:00:00.4", "id": "e3"}
                ]
            })))
            .mount(server)
            .await;
    }

    async fn feed(server: &MockServer, flights: serde_json::Value) {
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/Flights/Volanta/Slim"))
            .respond_with(ResponseTemplate::new(200).set_body_json(flights))
            .mount(server)
            .await;
    }

    async fn setup() -> (MockServer, VolantaClient, tempfile::TempDir, VolantaHub) {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        let client = VolantaClient::new(&server.uri()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let hub = VolantaHub::load(dir.path()).unwrap();
        (server, client, dir, hub)
    }

    #[tokio::test]
    async fn resolves_from_feed_and_profile_then_answers_status() {
        let (server, client, _dir, hub) = setup().await;
        feed(
            &server,
            json!([flight_json("f1", "id-chris", "EChris", false)]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/Profiles/Grounded"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "id-g"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/Profiles/Nobody"))
            .respond_with(ResponseTemplate::new(404))
            .expect(2)
            .mount(&server)
            .await;

        let mut poller = Poller::new(fixed(at(0)));
        let cfg = cfg(&["echris", "Grounded", "Nobody"]);
        let lines = poller
            .poll(&client, &hub, &cfg, at(0), &Lifecycle::new())
            .await;
        assert_eq!(lines, Some(Vec::new()), "nothing tracked, nothing posted");

        // Case-insensitive match against the feed, no profile call for it.
        assert!(
            matches!(hub.status("ECHRIS", at(0)).await, PilotStatus::Flying(f) if f.id == "f1")
        );
        assert_eq!(hub.status("grounded", at(0)).await, PilotStatus::NotFlying);
        assert_eq!(hub.status("nobody", at(0)).await, PilotStatus::Unresolved);
        let flying = hub.flying(&cfg.pilots).await.unwrap();
        assert_eq!(flying.len(), 1);
        assert_eq!(flying[0].0, "EChris");
        assert!(
            hub.any_live().await,
            "a flying pilot sets the active cadence"
        );

        // An unknown name is not looked up again within the hour, but is
        // once the hour is up.
        poller
            .poll(&client, &hub, &cfg, at(30), &Lifecycle::new())
            .await;
        poller
            .poll(&client, &hub, &cfg, at(60), &Lifecycle::new())
            .await;
    }

    #[tokio::test]
    async fn a_rated_landing_is_stored_once() {
        async fn stored(dir: &Path) -> Vec<Landing> {
            let hub = VolantaHub::load(dir).unwrap();
            hub.inner.into_inner().landings
        }

        let (server, client, dir, hub) = setup().await;
        let cfg = cfg(&["EChris"]);
        let mut poller = Poller::new(fixed(at(0)));
        let lifecycle = Lifecycle::new();
        feed(
            &server,
            json!([flight_json("f1", "id-chris", "EChris", false)]),
        )
        .await;
        poller.poll(&client, &hub, &cfg, at(0), &lifecycle).await;
        hub.track("EChris", "viewer", "id-viewer", at(0)).await;

        // Touchdown, but Volanta has not recorded it yet.
        let on_ground = json!([flight_json("f1", "id-chris", "EChris", true)]);
        feed(&server, on_ground.clone()).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/Flights/f1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"state": "Active"})))
            .mount(&server)
            .await;
        poller.poll(&client, &hub, &cfg, at(60), &lifecycle).await;
        poller.poll(&client, &hub, &cfg, at(61), &lifecycle).await;
        assert!(
            !dir.path().join(LANDINGS_FILENAME).exists(),
            "nothing rated, nothing written"
        );

        // The retry finds it.
        feed(&server, on_ground).await;
        flight_detail(&server, "Active").await;
        poller.poll(&client, &hub, &cfg, at(62), &lifecycle).await;
        let landings = stored(dir.path()).await;
        let [landing] = &landings[..] else {
            panic!("one landing: {landings:?}");
        };
        assert_eq!(
            (landing.user_id.as_str(), landing.pilot.as_str()),
            ("id-chris", "EChris")
        );
        assert_eq!(
            landing.rating.touchdown_at,
            "2026-11-24T13:00:00.4Z".parse().unwrap()
        );

        // Tracked again after landing, the same touchdown is announced again
        // at completion but not stored again.
        hub.untrack("EChris", "viewer", "id-viewer", false).await;
        hub.track("EChris", "viewer", "id-viewer", at(63)).await;
        feed(&server, json!([])).await;
        flight_detail(&server, "Completed").await;
        let lines = poller
            .poll(&client, &hub, &cfg, at(70), &lifecycle)
            .await
            .unwrap();
        assert!(
            lines[0].contains(rating::Grade::Smooth.label()),
            "{lines:?}"
        );
        assert_eq!(stored(dir.path()).await, landings);

        // Another landing of the same flight (a circuit) is its own entry.
        let mut second = landing.clone();
        second.rating.touchdown_at = at(90);
        hub.record_landing(&mut *hub.inner.lock().await, &second)
            .await;
        assert_eq!(stored(dir.path()).await, [landing.clone(), second]);
    }

    #[tokio::test]
    async fn damaged_landings_are_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(LANDINGS_FILENAME);
        crate::util::persist::atomic_save_ron_async(&"not landings", &file)
            .await
            .unwrap();
        let before = std::fs::read(&file).unwrap();
        assert!(VolantaHub::load(dir.path()).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    #[tokio::test]
    async fn tracked_flight_announces_and_survives_a_restart() {
        let (server, client, dir, hub) = setup().await;
        let cfg = cfg(&["EChris"]);
        let mut poller = Poller::new(fixed(at(0)));
        feed(
            &server,
            json!([flight_json("f1", "id-chris", "EChris", true)]),
        )
        .await;
        poller
            .poll(&client, &hub, &cfg, at(0), &Lifecycle::new())
            .await;

        assert!(matches!(
            hub.track("echris", "viewer", "id-viewer", at(0)).await,
            TrackOutcome::Tracking(_)
        ));
        assert_eq!(
            hub.track("EChris", "other", "id-other", at(0)).await,
            TrackOutcome::AlreadyTracked {
                by: "viewer".into()
            }
        );

        // Restart: a fresh hub from volanta.ron keeps the track and phase,
        // so the takeoff is announced once and nothing is re-announced.
        let hub = VolantaHub::load(dir.path()).unwrap();
        feed(
            &server,
            json!([flight_json("f1", "id-chris", "EChris", false)]),
        )
        .await;
        poller
            .poll(&client, &hub, &cfg, at(1), &Lifecycle::new())
            .await;
        let lines = poller
            .poll(&client, &hub, &cfg, at(2), &Lifecycle::new())
            .await
            .unwrap();
        let takeoff = state::Event::Takeoff {
            pilot: "EChris (VY1179)".into(),
            origin: Some("EDLP".into()),
            destination: Some("EDDG".into()),
        };
        assert_eq!(lines, vec![state::render(&takeoff)]);

        // Touchdown, slowed to taxi speed over two polls: rated from the
        // flight's landing event and announced right away.
        feed(
            &server,
            json!([flight_json("f1", "id-chris", "EChris", true)]),
        )
        .await;
        flight_detail(&server, "Active").await;
        poller
            .poll(&client, &hub, &cfg, at(60), &Lifecycle::new())
            .await;
        let lines = poller
            .poll(&client, &hub, &cfg, at(61), &Lifecycle::new())
            .await
            .unwrap();
        let [landed] = &lines[..] else {
            panic!("one landing line: {lines:?}");
        };
        assert!(
            landed.starts_with(&state::msg::landed(
                "EChris (VY1179)",
                state::msg::at("EDDG")
            )) && landed.contains(rating::Grade::Smooth.label()),
            "{landed}"
        );

        // Completion only adds the arrival.
        feed(&server, json!([])).await;
        flight_detail(&server, "Completed").await;
        let lines = poller
            .poll(&client, &hub, &cfg, at(70), &Lifecycle::new())
            .await
            .unwrap();
        let arrived = state::Event::Arrived {
            pilot: "EChris (VY1179)".into(),
            airport: Some("EDDG".into()),
            arrival: state::Arrival {
                distance_nm: Some(60),
                block: Some(SignedDuration::from_mins(65)),
            },
        };
        assert_eq!(lines, vec![state::render(&arrived)]);
        assert_eq!(
            hub.untrack("echris", "viewer", "id-viewer", false).await,
            UntrackOutcome::NotTracked
        );
    }

    /// A 429 on one request ends the poll's requests: no further profile
    /// lookup or flight detail goes out until `Retry-After` passed.
    #[tokio::test]
    async fn a_429_stops_every_further_request_in_the_poll() {
        let (server, client, _dir, hub) = setup().await;
        feed(&server, json!([])).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/Profiles/First"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/Profiles/Second"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "id-2"})))
            .expect(0)
            .mount(&server)
            .await;
        let mut poller = Poller::new(fixed(at(0)));
        poller
            .poll(
                &client,
                &hub,
                &cfg(&["First", "Second"]),
                at(0),
                &Lifecycle::new(),
            )
            .await;
        assert!(poller.blocked(at(0)));
    }

    /// The back-off runs from when the 429 arrived (the clock), not from the
    /// poll's start time, which a slow multi-request poll can leave behind.
    #[tokio::test]
    async fn rate_limit_pauses_polling_from_the_response_time() {
        let (server, client, _dir, hub) = setup().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "600"))
            .mount(&server)
            .await;
        let cfg = cfg(&["EChris"]);
        // The 429 arrives five minutes after the poll started.
        let mut poller = Poller::new(fixed(at(5)));
        assert!(poller.due(&cfg, false, at(0)));
        poller.last_poll = Some(at(0));
        poller
            .poll(&client, &hub, &cfg, at(0), &Lifecycle::new())
            .await;
        assert!(!poller.due(&cfg, false, at(14)), "inside Retry-After");
        assert!(poller.due(&cfg, false, at(15)));
        assert!(
            hub.flying(&cfg.pilots).await.is_none(),
            "no snapshot from a failed poll"
        );
    }

    #[test]
    fn cadence_follows_activity() {
        let cfg = cfg(&["a"]);
        let mut poller = Poller::new(fixed(at(0)));
        poller.last_poll = Some(at(0));
        let secs = |s: i64| at(0) + SignedDuration::from_secs(s);
        assert!(!poller.due(&cfg, true, secs(59)));
        assert!(poller.due(&cfg, true, secs(60)));
        assert!(!poller.due(&cfg, false, secs(179)));
        assert!(poller.due(&cfg, false, secs(180)));
    }

    #[tokio::test]
    async fn arm_and_untrack_permissions() {
        let (server, client, _dir, hub) = setup().await;
        feed(&server, json!([])).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/Profiles/Pilot"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "id-p"})))
            .mount(&server)
            .await;
        let cfg = cfg(&["Pilot"]);
        Poller::new(fixed(at(0)))
            .poll(&client, &hub, &cfg, at(0), &Lifecycle::new())
            .await;
        assert!(
            !hub.any_live().await,
            "nobody flying keeps the idle cadence"
        );

        assert_eq!(
            hub.track("pilot", "alice", "id-alice", at(0)).await,
            TrackOutcome::Armed
        );
        assert_eq!(
            hub.untrack("pilot", "bob", "id-bob", false).await,
            UntrackOutcome::NotAllowed { by: "alice".into() }
        );
        // Same login, other account: a freed name claimed by someone else.
        assert_eq!(
            hub.untrack("pilot", "alice", "id-new-alice", false).await,
            UntrackOutcome::NotAllowed { by: "alice".into() }
        );
        assert_eq!(
            hub.untrack("pilot", "bob", "id-bob", true).await,
            UntrackOutcome::Removed
        );
        hub.track("pilot", "alice", "id-alice", at(0)).await;
        assert_eq!(
            hub.untrack("pilot", "ALICE", "id-alice", false).await,
            UntrackOutcome::Removed
        );
        assert_eq!(
            hub.track("ghost", "alice", "id-alice", at(0)).await,
            TrackOutcome::Unresolved
        );
    }

    /// Polling follows `volanta.enabled`, applied live: on, the feed is
    /// fetched; off, the snapshot is dropped so `!vol` never serves stale
    /// positions.
    #[tokio::test]
    async fn handler_polls_only_while_enabled() {
        let (server, client, _dir, hub) = setup().await;
        feed(
            &server,
            json!([flight_json("f1", "id-chris", "EChris", false)]),
        )
        .await;
        let hub = Arc::new(hub);
        let mut settings = crate::settings::Settings::compiled_defaults();
        settings.volanta = cfg(&["EChris"]);
        let changes = Arc::new(tokio::sync::Notify::new());
        let handle = SettingsHandle::with_changes(settings.clone(), changes.clone());
        // Never sends: nothing is tracked, so no connection is made.
        let (_incoming, irc) = twitch_irc::TwitchIRCClient::<
            twitch_irc::SecureTCPTransport,
            twitch_irc::login::StaticLoginCredentials,
        >::new(twitch_irc::ClientConfig::default());
        let lifecycle = Lifecycle::new();
        let task = tokio::spawn(run_volanta_handler(
            crate::twitch::ChatSender::new(Arc::new(irc), None),
            "chan".into(),
            handle.clone(),
            hub.clone(),
            client,
            fixed(at(0)),
            lifecycle.clone(),
        ));
        // Wake the loop (as a settings save does) until `!vol` has data or not.
        let until_snapshot = |want: bool| {
            let (hub, changes) = (hub.clone(), changes.clone());
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while hub.flying(&["EChris".into()]).await.is_some() != want {
                        changes.notify_waiters();
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .is_ok()
            }
        };

        assert!(until_snapshot(true).await, "enabled: the feed is polled");
        settings.volanta.enabled = false;
        handle.store(Arc::new(settings));
        assert!(until_snapshot(false).await, "disabled: snapshot dropped");

        lifecycle.request_graceful_stop();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    /// A closed browser tab drops the request in the middle of the write.
    #[tokio::test]
    async fn a_track_dropped_while_saving_is_saved_later() {
        let (_server, _client, _dir, hub) = setup().await;
        hub.inner
            .lock()
            .await
            .state
            .ids
            .insert("echris".into(), "id-chris".into());
        let mut request = Box::pin(hub.track("EChris", "viewer", "id-viewer", at(0)));
        let pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(request.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(pending, "still writing");
        drop(request);

        let state = &hub.inner.lock().await.state;
        assert!(state.tracks.contains_key("id-chris"));
        assert!(state.unsaved);
    }

    /// Without the retry, a restart brings back a track whose removal was not
    /// written. Volanta is disabled, so no poll could write it either.
    #[tokio::test]
    async fn failed_save_is_retried_on_the_next_wake() {
        let (_server, client, dir, hub) = setup().await;
        let file = dir.path().join(FILENAME);
        hub.inner
            .lock()
            .await
            .state
            .ids
            .insert("echris".into(), "id-chris".into());
        hub.track("EChris", "viewer", "id-viewer", at(0)).await;
        // A directory in the file's place fails the rename.
        tokio::fs::remove_file(&file).await.unwrap();
        tokio::fs::create_dir(&file).await.unwrap();
        assert_eq!(
            hub.untrack("EChris", "viewer", "id-viewer", false).await,
            UntrackOutcome::Removed
        );
        tokio::fs::remove_dir(&file).await.unwrap();

        let mut settings = crate::settings::Settings::compiled_defaults();
        settings.volanta.enabled = false;
        let changes = Arc::new(tokio::sync::Notify::new());
        // Never sends: nothing is tracked, so no connection is made.
        let (_incoming, irc) = twitch_irc::TwitchIRCClient::<
            twitch_irc::SecureTCPTransport,
            twitch_irc::login::StaticLoginCredentials,
        >::new(twitch_irc::ClientConfig::default());
        let lifecycle = Lifecycle::new();
        let task = tokio::spawn(run_volanta_handler(
            crate::twitch::ChatSender::new(Arc::new(irc), None),
            "chan".into(),
            SettingsHandle::with_changes(settings, changes.clone()),
            Arc::new(hub),
            client,
            fixed(at(0)),
            lifecycle.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !tokio::fs::try_exists(&file).await.unwrap() {
                changes.notify_waiters();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the failed write is retried");

        let restarted = VolantaHub::load(dir.path()).unwrap();
        assert_eq!(
            restarted
                .untrack("EChris", "viewer", "id-viewer", false)
                .await,
            UntrackOutcome::NotTracked
        );
        lifecycle.request_graceful_stop();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
}
