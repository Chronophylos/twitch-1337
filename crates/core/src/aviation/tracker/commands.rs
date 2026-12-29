use std::path::Path;
use std::sync::Arc;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use tokio::sync::mpsc;
use tokio::task::JoinError;
use tracing::{Instrument as _, info, warn};
use twitch_irc::{login::LoginCredentials, message::PrivmsgMessage, transport::Transport};

use crate::aviation::location::icao_callsign;
use crate::aviation::{AdsbProvider, AviationClient, AviationstackFlightMetadata};
use crate::commands::reply_emotes::{ReplyEmoteCategory, error_reply};
use crate::lifecycle::{Lifecycle, TaskCompletion, TaskGroup};
use crate::settings::SettingsHandle;
use crate::twitch::ChatSender;
use crate::util::clock::Clock;

use super::{
    ArrivalPingError, CachedFlightInfo, FlightIdentifier, FlightPhase, FlightTrackerState,
    HexSource, TargetConfirmation, TrackedFlight, TrackerCommand, build_flight_view,
    decision_event::{DebugHttpOutcome, FlightTrackerDebugEvent},
    format::{self, msg_aviationstack_info, msg_track_started},
    metadata::{
        apply_aviationstack_metadata, metadata_callsign, normalize_flight_code, seed_flight_aliases,
    },
    schedule::{awaited_date, is_pending_unknown, poll_readiness},
    state::save_tracker_state,
};

use super::{
    MAX_FLIGHTS_PER_USER, MAX_PENDING_UNKNOWN_FLIGHTS, MAX_PENDING_UNKNOWN_PER_USER,
    MAX_TRACKED_FLIGHTS, POLL_SPACING,
};

use super::advance::{
    Emit, FlightUpdate, Observation, PollOutcome, RemovalReason, apply_route_outcome,
    flight_matches_callsign, format_emit, last_seen_age_secs,
};
use super::poll_cycle::{
    AdsbLookup, complete_poll_cycle, fetch_observation, fetch_route, plan_adsb_lookup,
};
use super::poll_decision::{PollPlan, poll_plan};
use super::schedule::PollReadiness;

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    use jiff::civil::Date;

    use super::{MAX_FLIGHTS_PER_USER, MAX_PENDING_UNKNOWN_FLIGHTS, MAX_TRACKED_FLIGHTS};

    pub const AVIATIONSTACK_FALLBACK: &str = " | AviationStack nix, ADS-B-only";
    pub const ADSB_FAILED: &str = "ADS-B Anfrage fehlgeschlagen";
    pub const ADSB_TIMEOUT: &str = "ADS-B Anfrage Timeout";
    pub const DATE_NEEDS_FLIGHT_NUMBER: &str = "Ein Datum geht nur mit Flugnummer, nicht mit hex";
    pub const DATE_NEEDS_AVIATIONSTACK: &str = "Tracken nach Datum geht nur mit AviationStack";
    pub const OWNER_PING: &str = " | Ping bei Descent und Landung";
    pub const UNTRACK_DENIED: &str = "Nur der Tracker oder Mods können das untracking machen";

    pub fn departure_date(date: Date) -> String {
        format!(" | Abflug am {}", date.strftime("%d.%m.%Y"))
    }
    pub fn awaiting_schedule(date: Date) -> String {
        format!("{}, Flugplan kommt am Flugtag", departure_date(date))
    }
    pub fn already_over(id: impl Display, date: Date) -> String {
        format!("{id} vom {} ist schon gelandet", date.strftime("%d.%m.%Y"))
    }
    pub fn no_schedule(id: impl Display, date: Date) -> String {
        format!(
            "Kein Flugplan für {id} am {} gefunden",
            date.strftime("%d.%m.%Y")
        )
    }
    pub fn global_limit() -> String {
        format!("Maximal {MAX_TRACKED_FLIGHTS} Flüge gleichzeitig")
    }
    pub fn user_limit() -> String {
        format!("Du trackst schon {MAX_FLIGHTS_PER_USER} Flüge")
    }
    pub fn already_tracked(id: impl Display) -> String {
        format!("{id} wird schon getrackt")
    }
    pub fn not_found_in_adsb(id: impl Display) -> String {
        format!("{id} nicht gefunden im ADS-B")
    }
    pub fn pending_user_limit(id: impl Display) -> String {
        format!("{id} nicht gefunden und du wartest schon auf einen unbekannten Flug")
    }
    pub fn pending_global_limit(id: impl Display) -> String {
        format!(
            "{id} nicht gefunden und schon {MAX_PENDING_UNKNOWN_FLIGHTS} unbekannte Flüge warten auf ADS-B"
        )
    }
    pub fn not_found(id: impl Display) -> String {
        format!("{id} nicht gefunden")
    }
    pub fn untracked(name: impl Display) -> String {
        format!("{name} wird nicht mehr getrackt Okayge")
    }
}

fn find_index_by_identifier(
    flights: &[TrackedFlight],
    identifier: &FlightIdentifier,
) -> Option<usize> {
    flights
        .iter()
        .position(|flight| &flight.identifier == identifier)
}

/// The first flight that goes by `query`, as typed or as the ICAO callsign of an
/// IATA number.
fn find_flight_by(
    flights: &[TrackedFlight],
    query: &str,
    goes_by: fn(&TrackedFlight, &str) -> bool,
) -> Option<usize> {
    let query = query.to_uppercase();
    let callsign = icao_callsign(&query);
    [Some(query.as_str()), callsign.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|name| flights.iter().position(|flight| goes_by(flight, name)))
}

fn find_flight_by_own_name(flights: &[TrackedFlight], query: &str) -> Option<usize> {
    find_flight_by(flights, query, |flight, name| {
        flight_matches_callsign(flight, name)
            || flight.identifier.as_str().eq_ignore_ascii_case(name)
            || flight
                .hex
                .as_deref()
                .is_some_and(|hex| hex.eq_ignore_ascii_case(name))
    })
}

/// Also finds a flight by the callsign its aircraft transmits.
/// Own names come first: that callsign may be another flight's name.
pub(crate) fn find_flight_index(flights: &[TrackedFlight], query: &str) -> Option<usize> {
    find_flight_by_own_name(flights, query).or_else(|| {
        find_flight_by(flights, query, |flight, name| {
            flight
                .observed_callsign
                .as_deref()
                .is_some_and(|observed| observed.eq_ignore_ascii_case(name))
        })
    })
}

fn duplicate_tracking_exists(
    state: &FlightTrackerState,
    identifier: &FlightIdentifier,
    callsign: Option<&str>,
    hex: Option<&str>,
) -> bool {
    [Some(identifier.as_str()), callsign]
        .into_iter()
        .flatten()
        .any(|name| find_flight_index(&state.flights, name).is_some())
        || hex.is_some_and(|hex| {
            state.flights.iter().any(|f| {
                f.hex
                    .as_deref()
                    .is_some_and(|existing| existing.eq_ignore_ascii_case(hex))
            })
        })
}

/// Reply to a `!track` whose ADS-B lookup did not find the flight.
fn adsb_discard_reply(
    settings: &SettingsHandle,
    identifier: &FlightIdentifier,
    outcome: &PollOutcome,
) -> String {
    match outcome {
        PollOutcome::Hit(_) | PollOutcome::Miss => error_reply(
            settings,
            ReplyEmoteCategory::Invalid,
            msg::not_found_in_adsb(identifier),
        ),
        PollOutcome::Error => error_reply(settings, ReplyEmoteCategory::Failure, msg::ADSB_FAILED),
        PollOutcome::Timeout => {
            error_reply(settings, ReplyEmoteCategory::Timeout, msg::ADSB_TIMEOUT)
        }
    }
}

fn track_started_response(
    flight: &TrackedFlight,
    aviationstack_info: Option<&str>,
    aviationstack_fallback: bool,
) -> String {
    let mut response = msg_track_started(flight);
    if let Some(info) = aviationstack_info {
        response.push_str(" | ");
        response.push_str(info);
    }
    if aviationstack_fallback {
        response.push_str(msg::AVIATIONSTACK_FALLBACK);
    }
    response
}

fn append_consumed_emits(
    response: &mut String,
    flight: &TrackedFlight,
    emits: &[Emit],
    now: Timestamp,
) {
    for emit in emits {
        match emit {
            Emit::AdsbVisible | Emit::TrackingLost | Emit::PendingExpired => {}
            other => {
                response.push_str(" | ");
                response.push_str(&format_emit(flight, other, now));
            }
        }
    }
}

struct AviationstackLookup {
    checked: bool,
    metadata: Option<AviationstackFlightMetadata>,
    cache_changed: bool,
}

fn push_cache_alias(aliases: &mut Vec<String>, value: Option<&str>) {
    let Some(alias) = value.and_then(normalize_flight_code) else {
        return;
    };
    if !aliases
        .iter()
        .any(|known| known.eq_ignore_ascii_case(&alias))
    {
        aliases.push(alias);
    }
}

fn query_cache_aliases(identifier: &FlightIdentifier, callsign: Option<&str>) -> Vec<String> {
    let mut aliases = Vec::new();
    if matches!(identifier, FlightIdentifier::Callsign(_)) {
        push_cache_alias(&mut aliases, Some(identifier.as_str()));
    }
    push_cache_alias(&mut aliases, callsign);
    aliases
}

fn metadata_cache_aliases(metadata: &AviationstackFlightMetadata) -> Vec<String> {
    let mut aliases = Vec::new();
    push_cache_alias(&mut aliases, metadata.flight_iata.as_deref());
    push_cache_alias(&mut aliases, metadata.flight_icao.as_deref());
    push_cache_alias(&mut aliases, metadata.operating_flight_iata.as_deref());
    push_cache_alias(&mut aliases, metadata_callsign(metadata).as_deref());
    aliases
}

fn metadata_flight_date(metadata: &AviationstackFlightMetadata) -> Option<String> {
    metadata
        .flight_date
        .as_deref()
        .map(str::trim)
        .filter(|date| !date.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            metadata
                .departure_scheduled
                .as_ref()
                .or(metadata.arrival_scheduled.as_ref())
                .or(metadata.arrival_estimated.as_ref())
                .map(|dt| dt.to_zoned_datetime(TimeZone::UTC).date().to_string())
        })
}

fn flight_info_cache_expiry(
    metadata: Option<&AviationstackFlightMetadata>,
    now: Timestamp,
) -> Timestamp {
    let Some(metadata) = metadata else {
        return now + SignedDuration::from_mins(10);
    };

    if metadata
        .flight_status
        .as_deref()
        .is_some_and(|status| status.eq_ignore_ascii_case("landed"))
    {
        return now + SignedDuration::from_hours(24);
    }

    let arrival = metadata
        .arrival_actual
        .as_ref()
        .cloned()
        .or_else(|| metadata.arrival_estimated.as_ref().cloned())
        .or_else(|| metadata.arrival_scheduled.as_ref().cloned());
    let expires_at = arrival
        .map(|arrival| arrival + SignedDuration::from_hours(4))
        .unwrap_or_else(|| now + SignedDuration::from_hours(4));
    if expires_at > now {
        expires_at
    } else {
        now + SignedDuration::from_hours(4)
    }
}

fn prune_flight_info_cache(state: &mut FlightTrackerState, now: Timestamp) -> bool {
    let before = state.flight_info_cache.len();
    state
        .flight_info_cache
        .retain(|entry| !entry.is_expired(now) && entry.is_current());
    before != state.flight_info_cache.len()
}

fn cached_flight_info(
    state: &FlightTrackerState,
    aliases: &[String],
    now: Timestamp,
) -> Option<Option<AviationstackFlightMetadata>> {
    state
        .flight_info_cache
        .iter()
        .filter(|entry| {
            !entry.is_expired(now) && entry.is_current() && entry.matches_any_alias(aliases)
        })
        .max_by_key(|entry| entry.cached_at)
        .map(|entry| entry.metadata.clone())
}

fn upsert_flight_info_cache(
    state: &mut FlightTrackerState,
    query_aliases: &[String],
    metadata: Option<AviationstackFlightMetadata>,
    now: Timestamp,
) {
    let mut aliases = query_aliases.to_vec();
    let flight_date = metadata.as_ref().and_then(metadata_flight_date);
    if let Some(metadata) = metadata.as_ref() {
        for alias in metadata_cache_aliases(metadata) {
            push_cache_alias(&mut aliases, Some(&alias));
        }
    }
    if aliases.is_empty() {
        return;
    }

    let expires_at = flight_info_cache_expiry(metadata.as_ref(), now);
    if let Some(entry) = state.flight_info_cache.iter_mut().find(|entry| {
        entry.matches_any_alias(&aliases)
            && (entry.flight_date == flight_date
                || entry.flight_date.is_none()
                || flight_date.is_none())
    }) {
        for alias in aliases {
            push_cache_alias(&mut entry.aliases, Some(&alias));
        }
        entry.flight_date = flight_date;
        entry.metadata = metadata;
        entry.cached_at = now;
        entry.expires_at = expires_at;
        entry.cache_version = super::FLIGHT_INFO_CACHE_VERSION;
        return;
    }

    state.flight_info_cache.push(CachedFlightInfo {
        aliases,
        flight_date,
        metadata,
        cached_at: now,
        expires_at,
        cache_version: super::FLIGHT_INFO_CACHE_VERSION,
    });
}

async fn lookup_aviationstack_metadata(
    state: &mut FlightTrackerState,
    aviation_client: &AviationClient,
    identifier: &FlightIdentifier,
    callsign: Option<&str>,
    now: Timestamp,
) -> AviationstackLookup {
    let cache_changed = prune_flight_info_cache(state, now);
    let query_aliases = query_cache_aliases(identifier, callsign);
    if query_aliases.is_empty() {
        return AviationstackLookup {
            checked: false,
            metadata: None,
            cache_changed,
        };
    }

    if let Some(metadata) = cached_flight_info(state, &query_aliases, now) {
        return AviationstackLookup {
            checked: true,
            metadata,
            cache_changed,
        };
    }

    if !aviation_client.aviationstack_enabled() {
        return AviationstackLookup {
            checked: false,
            metadata: None,
            cache_changed,
        };
    }

    match aviation_client
        .get_aviationstack_flight_metadata(identifier, callsign, None)
        .await
    {
        Ok(metadata) => {
            upsert_flight_info_cache(state, &query_aliases, metadata.clone(), now);
            AviationstackLookup {
                checked: true,
                metadata,
                cache_changed: true,
            }
        }
        Err(e) => {
            crate::log_handled!(warn, e, identifier = %identifier, "Aviationstack metadata lookup failed");
            AviationstackLookup {
                checked: true,
                metadata: None,
                cache_changed,
            }
        }
    }
}

fn flight_label(flight: &TrackedFlight) -> &str {
    flight
        .callsign
        .as_deref()
        .unwrap_or(flight.identifier.as_str())
}

/// Removes the flight at `idx` and returns its name.
async fn remove_flight_at(
    state: &mut FlightTrackerState,
    idx: usize,
    data_dir: &Path,
    source: &str,
    clock: &dyn Clock,
) -> String {
    let flight = &state.flights[idx];
    let label = flight_label(flight).to_owned();
    let last_seen_age = last_seen_age_secs(flight, clock.now_utc());
    FlightTrackerDebugEvent::tracking_removal(flight, source, last_seen_age).emit();
    state.flights.remove(idx);
    save_tracker_state(data_dir, state).await;
    info!(identifier = %label, source = %source, "Flight untracked");
    label
}

async fn process_latency_sensitive_command(
    cmd: TrackerCommand,
    state: &mut FlightTrackerState,
    data_dir: &Path,
    clock: &dyn Clock,
) -> Option<TrackerCommand> {
    match cmd {
        TrackerCommand::Snapshot { reply } => {
            let now = clock.now_utc();
            reply.send(build_flight_view(state, now)).ok();
            None
        }
        TrackerCommand::DeleteFromWeb { identifier, reply } => {
            // The row may be gone already, and its name may be what another flight's aircraft transmits.
            let removed = match find_flight_by_own_name(&state.flights, &identifier) {
                Some(idx) => Some(remove_flight_at(state, idx, data_dir, "web", clock).await),
                None => None,
            };
            reply.send(removed).ok();
            None
        }
        TrackerCommand::SetArrivalPing {
            identifier,
            requested_by_id,
            ping,
            reply,
        } => {
            let result = match find_flight_index(&state.flights, &identifier) {
                None => Err(ArrivalPingError::NotTracked),
                Some(idx) if state.flights[idx].tracked_by_id != requested_by_id => {
                    Err(ArrivalPingError::NotOwner)
                }
                Some(idx) => {
                    state.flights[idx].ping_owner = ping;
                    save_tracker_state(data_dir, state).await;
                    let by_own_name = find_flight_by_own_name(&state.flights, &identifier);
                    Ok(if by_own_name.is_some() {
                        identifier
                    } else {
                        flight_label(&state.flights[idx]).to_owned()
                    })
                }
            };
            reply.send(result).ok();
            None
        }
        other => Some(other),
    }
}

/// Between two poll results only reads are answered.
/// A command that saves waits for the end of the cycle: saving earlier would keep phase changes that were not announced yet.
fn answer_queued_snapshots(
    cmd_rx: &mut Option<&mut mpsc::Receiver<TrackerCommand>>,
    state: &FlightTrackerState,
    clock: &dyn Clock,
    deferred_commands: &mut Vec<TrackerCommand>,
) {
    let Some(cmd_rx) = cmd_rx.as_mut() else {
        return;
    };
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            TrackerCommand::Snapshot { reply } => {
                reply.send(build_flight_view(state, clock.now_utc())).ok();
            }
            other => deferred_commands.push(other),
        }
    }
}

pub(crate) async fn process_command<T, L>(
    cmd: TrackerCommand,
    state: &mut FlightTrackerState,
    sender: &Arc<ChatSender<T, L>>,
    settings: &SettingsHandle,
    aviation_client: &AviationClient,
    data_dir: &Path,
    clock: &dyn Clock,
) where
    T: Transport,
    L: LoginCredentials,
{
    match cmd {
        TrackerCommand::Track {
            identifier,
            date,
            ping,
            requested_by,
            requested_by_id,
            reply_to,
        } => {
            handle_track(
                identifier,
                date,
                ping,
                &requested_by,
                &requested_by_id,
                &reply_to.privmsg,
                state,
                &sender.answering(&reply_to),
                settings,
                aviation_client,
                data_dir,
                clock,
            )
            .await;
        }
        TrackerCommand::Untrack {
            identifier,
            requested_by,
            requested_by_id,
            is_mod,
            reply_to,
        } => {
            handle_untrack(
                &identifier,
                &requested_by,
                &requested_by_id,
                is_mod,
                &reply_to.privmsg,
                state,
                &sender.answering(&reply_to),
                settings,
                data_dir,
                clock,
            )
            .await;
        }
        cmd @ (TrackerCommand::Snapshot { .. }
        | TrackerCommand::DeleteFromWeb { .. }
        | TrackerCommand::SetArrivalPing { .. }) => {
            let _ = process_latency_sensitive_command(cmd, state, data_dir, clock).await;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "command handler threads tracker state, client, and reply context"
)]
async fn handle_track<T, L>(
    mut identifier: FlightIdentifier,
    date: Option<Date>,
    ping: bool,
    requested_by: &str,
    requested_by_id: &str,
    reply_to: &PrivmsgMessage,
    state: &mut FlightTrackerState,
    sender: &Arc<ChatSender<T, L>>,
    settings: &SettingsHandle,
    aviation_client: &AviationClient,
    data_dir: &Path,
    clock: &dyn Clock,
) where
    T: Transport,
    L: LoginCredentials,
{
    if date.is_some() {
        // A date only fits a flight number.
        if let Some(flight) = identifier.flight_reading() {
            identifier = flight;
        }
        let refusal = if matches!(&identifier, FlightIdentifier::Hex(_)) {
            Some(msg::DATE_NEEDS_FLIGHT_NUMBER)
        } else if !aviation_client.aviationstack_enabled() {
            Some(msg::DATE_NEEDS_AVIATIONSTACK)
        } else {
            None
        };
        if let Some(refusal) = refusal {
            let reply = error_reply(settings, ReplyEmoteCategory::Invalid, refusal);
            sender.reply(reply_to, reply).await;
            return;
        }
    }

    if state.flights.len() >= MAX_TRACKED_FLIGHTS {
        let reply = error_reply(settings, ReplyEmoteCategory::Limit, msg::global_limit());
        sender.reply(reply_to, reply).await;
        return;
    }

    let user_count = state
        .flights
        .iter()
        .filter(|f| f.tracked_by_id == requested_by_id)
        .count();
    if user_count >= MAX_FLIGHTS_PER_USER {
        let reply = error_reply(settings, ReplyEmoteCategory::Limit, msg::user_limit());
        sender.reply(reply_to, reply).await;
        return;
    }

    if duplicate_tracking_exists(state, &identifier, None, None) {
        let reply = error_reply(
            settings,
            ReplyEmoteCategory::Invalid,
            msg::already_tracked(&identifier),
        );
        sender.reply(reply_to, reply).await;
        return;
    }

    // The input may be both a hex and a flight number.
    // It is the aircraft if that is in the air now, otherwise the flight.
    let mut hex_observation = None;
    let mut from_hex = false;
    if let Some(flight) = identifier.flight_reading() {
        let plan = AdsbLookup::Hex {
            hex: identifier.as_str().to_owned(),
        };
        let observation = fetch_observation(plan, aviation_client).await;
        match &observation.outcome {
            PollOutcome::Hit(_) => hex_observation = Some(observation),
            PollOutcome::Miss => {
                identifier = flight;
                from_hex = true;
            }
            outcome @ (PollOutcome::Error | PollOutcome::Timeout) => {
                let reply = adsb_discard_reply(settings, &identifier, outcome);
                sender.reply(reply_to, reply).await;
                return;
            }
        }
    }

    let resolved_callsign = match &identifier {
        FlightIdentifier::Callsign(cs) => Some(aviation_client.resolve_callsign(cs).await),
        FlightIdentifier::Hex(_) => None,
    };

    if let Some(resolved) = &resolved_callsign
        && !resolved.eq_ignore_ascii_case(identifier.as_str())
        && duplicate_tracking_exists(state, &identifier, Some(resolved), None)
    {
        let reply = error_reply(
            settings,
            ReplyEmoteCategory::Invalid,
            msg::already_tracked(&identifier),
        );
        sender.reply(reply_to, reply).await;
        return;
    }

    let now = clock.now_utc();
    // With a date the schedule lookup follows once the route is known.
    let undated_callsign = date.is_none() && matches!(&identifier, FlightIdentifier::Callsign(_));
    let aviationstack_lookup = if undated_callsign {
        lookup_aviationstack_metadata(
            state,
            aviation_client,
            &identifier,
            resolved_callsign.as_deref(),
            now,
        )
        .await
    } else {
        AviationstackLookup {
            checked: false,
            metadata: None,
            cache_changed: false,
        }
    };
    let AviationstackLookup {
        checked: aviationstack_checked,
        metadata,
        cache_changed,
    } = aviationstack_lookup;
    // Saved here because the flight may still be refused: the plan has 100 requests a month.
    if cache_changed {
        save_tracker_state(data_dir, state).await;
    }
    let mut aviationstack_info = metadata
        .as_ref()
        .map(|metadata| msg_aviationstack_info(metadata, now));
    if undated_callsign {
        let outcome = if metadata.is_some() {
            DebugHttpOutcome::success("aviationstack", "flight_metadata")
        } else {
            DebugHttpOutcome::miss("aviationstack", "flight_metadata")
        };
        FlightTrackerDebugEvent::aviationstack_metadata(
            &identifier,
            resolved_callsign.as_deref(),
            outcome,
            metadata.as_ref(),
        )
        .emit();
    }
    let aviationstack_fallback = aviationstack_checked
        && metadata.is_none()
        && matches!(&identifier, FlightIdentifier::Callsign(_));
    if aviationstack_fallback {
        warn!(identifier = %identifier, "AviationStack did not resolve flight; falling back to ADS-B-only tracking");
    }

    let initial_hex = match &identifier {
        FlightIdentifier::Hex(hex) => Some(hex.clone()),
        FlightIdentifier::Callsign(_) => None,
    };
    let mut flight = TrackedFlight {
        identifier: identifier.clone(),
        callsign: resolved_callsign.clone(),
        alias_callsigns: Vec::new(),
        hex: initial_hex,
        hex_source: matches!(&identifier, FlightIdentifier::Hex(_)).then_some(HexSource::UserInput),
        observed_callsign: None,
        target_confirmation: TargetConfirmation::Pending,
        phase: FlightPhase::Unknown,
        route: None,
        aircraft_type: None,
        altitude_ft: None,
        vertical_rate_fpm: None,
        ground_speed_kts: None,
        lat: None,
        lon: None,
        squawk: None,
        tracked_by: requested_by.to_string(),
        tracked_by_id: requested_by_id.to_string(),
        tracked_at: now,
        last_seen: None,
        last_visible_at: None,
        last_phase_change: None,
        polls_since_change: 0,
        takeoff_at: None,
        aviationstack_checked,
        scheduled_departure_at: None,
        last_adsb_poll_at: None,
        flight_date: date,
        schedule_checked_at: None,
        ping_owner: ping,
        arrival_announced: false,
        expected_arrival_at: None,
        signal_gap: false,
        absent_secs: 0,
        divert: Default::default(),
        dest_lat: None,
        dest_lon: None,
        route_failed_at: None,
    };
    seed_flight_aliases(&mut flight);

    if let Some(metadata) = metadata.clone() {
        apply_aviationstack_metadata(&mut flight, metadata);
    }
    if let Some(date) = date {
        // The route tells which time zone the date is in.
        resolve_route_if_needed(&mut flight, aviation_client, now).await;
        if poll_readiness(&flight, now) == PollReadiness::Due {
            let schedule = lookup_schedule(&mut flight, date, aviation_client, now).await;
            let refusal = match &schedule {
                Some(metadata) if is_over(metadata, now) => {
                    Some(msg::already_over(&identifier, date))
                }
                None if poll_readiness(&flight, now) == PollReadiness::Expired => {
                    Some(msg::no_schedule(&identifier, date))
                }
                _ => None,
            };
            if let Some(refusal) = refusal {
                let reply = error_reply(settings, ReplyEmoteCategory::Invalid, refusal);
                sender.reply(reply_to, reply).await;
                return;
            }
            aviationstack_info = schedule.map(|metadata| msg_aviationstack_info(&metadata, now));
        }
    }
    if duplicate_tracking_exists(
        state,
        &identifier,
        flight.callsign.as_deref(),
        flight.hex.as_deref(),
    ) {
        let reply = error_reply(
            settings,
            ReplyEmoteCategory::Invalid,
            msg::already_tracked(&identifier),
        );
        sender.reply(reply_to, reply).await;
        return;
    }

    // Neither ADS-B nor a current record shows that this flight exists.
    let refuse_unseen = from_hex
        && !metadata
            .as_ref()
            .is_some_and(|metadata| metadata.is_ahead_or_under_way(now));
    let keep_pending = matches!(&identifier, FlightIdentifier::Callsign(_))
        && aviation_client.aviationstack_enabled()
        && !refuse_unseen;

    let mut first_cycle: Option<FlightUpdate> = None;
    match poll_readiness(&flight, now) {
        PollReadiness::NotDue(_) if refuse_unseen => {
            let reply = adsb_discard_reply(settings, &identifier, &PollOutcome::Miss);
            sender.reply(reply_to, reply).await;
            return;
        }
        PollReadiness::NotDue(_) => {}
        PollReadiness::Due | PollReadiness::Expired => {
            let observation = match hex_observation {
                Some(observation) => observation,
                None => {
                    if from_hex {
                        tokio::time::sleep(POLL_SPACING).await;
                    }
                    fetch_observation(plan_adsb_lookup(&flight), aviation_client).await
                }
            };
            let discard_reply = adsb_discard_reply(settings, &identifier, &observation.outcome);
            match complete_poll_cycle(&mut flight, observation, now, aviation_client).await {
                Some(update) => {
                    // An old record's aircraft may fly as another flight now.
                    let seed_applied = if refuse_unseen {
                        flight.target_confirmation == TargetConfirmation::ConfirmedByCallsign
                    } else {
                        flight.last_visible_at.is_some()
                    };
                    if !seed_applied && !keep_pending {
                        sender.reply(reply_to, discard_reply).await;
                        return;
                    }
                    first_cycle = Some(update);
                }
                None => {
                    if !keep_pending {
                        sender.reply(reply_to, discard_reply).await;
                        return;
                    }
                }
            }
        }
    }

    if date.is_none()
        && aviation_client.aviationstack_enabled()
        && !flight.aviationstack_checked
        && flight.callsign.is_some()
    {
        flight.aviationstack_checked = true;
        let lookup = lookup_aviationstack_metadata(
            state,
            aviation_client,
            &identifier,
            flight.callsign.as_deref(),
            now,
        )
        .await;
        let outcome = if lookup.metadata.is_some() {
            DebugHttpOutcome::success("aviationstack", "flight_metadata")
        } else {
            DebugHttpOutcome::miss("aviationstack", "flight_metadata")
        };
        FlightTrackerDebugEvent::aviationstack_metadata(
            &identifier,
            flight.callsign.as_deref(),
            outcome,
            lookup.metadata.as_ref(),
        )
        .emit();
        if let Some(metadata) = lookup.metadata {
            apply_aviationstack_metadata(&mut flight, metadata);
        }
    }

    if duplicate_tracking_exists(
        state,
        &identifier,
        flight.callsign.as_deref(),
        flight.hex.as_deref(),
    ) {
        let reply = error_reply(
            settings,
            ReplyEmoteCategory::Invalid,
            msg::already_tracked(&identifier),
        );
        sender.reply(reply_to, reply).await;
        return;
    }

    if let Some(rejection) = pending_unknown_rejection(settings, state, &flight) {
        sender.reply(reply_to, rejection).await;
        return;
    }

    if date.is_none() {
        resolve_route_if_needed(&mut flight, aviation_client, now).await;
    }

    let mut response = track_started_response(
        &flight,
        aviationstack_info.as_deref(),
        aviationstack_fallback,
    );
    if let Some(date) = awaited_date(&flight) {
        response.push_str(&msg::awaiting_schedule(date));
    } else if let Some(date) = date {
        response.push_str(&msg::departure_date(date));
    }
    if ping {
        response.push_str(msg::OWNER_PING);
    }
    if let Some(update) = first_cycle {
        for event in update.debug {
            event.emit();
        }
        append_consumed_emits(&mut response, &flight, &update.emits, now);
        flight.arrival_announced = update.emits.iter().any(is_arrival);
    }
    FlightTrackerDebugEvent::track_started(&flight).emit();
    state.flights.push(flight);
    save_tracker_state(data_dir, state).await;

    info!(identifier = %identifier, requested_by = %requested_by, "Flight tracking started");
    sender.reply(reply_to, response).await;
}

/// A pending-unknown flight (no ADS-B sighting, no Aviationstack schedule)
/// holds a slot for up to 24 h, so their total and per-user count is capped
/// below the slot limits: unknown callsigns cannot fill every slot.
fn pending_unknown_rejection(
    settings: &SettingsHandle,
    state: &FlightTrackerState,
    flight: &TrackedFlight,
) -> Option<String> {
    if !is_pending_unknown(flight) {
        return None;
    }
    let identifier = &flight.identifier;
    let (mut total, mut by_user) = (0, 0);
    for f in state.flights.iter().filter(|f| is_pending_unknown(f)) {
        total += 1;
        if f.tracked_by_id == flight.tracked_by_id {
            by_user += 1;
        }
    }
    if by_user >= MAX_PENDING_UNKNOWN_PER_USER {
        return Some(error_reply(
            settings,
            ReplyEmoteCategory::Limit,
            msg::pending_user_limit(identifier),
        ));
    }
    if total >= MAX_PENDING_UNKNOWN_FLIGHTS {
        return Some(error_reply(
            settings,
            ReplyEmoteCategory::Limit,
            msg::pending_global_limit(identifier),
        ));
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "command handler threads shared tracker deps + injected clock"
)]
async fn handle_untrack<T, L>(
    identifier: &str,
    requested_by: &str,
    requested_by_id: &str,
    is_mod: bool,
    reply_to: &PrivmsgMessage,
    state: &mut FlightTrackerState,
    sender: &Arc<ChatSender<T, L>>,
    settings: &SettingsHandle,
    data_dir: &Path,
    clock: &dyn Clock,
) where
    T: Transport,
    L: LoginCredentials,
{
    let Some(idx) = find_flight_index(&state.flights, identifier) else {
        let reply = error_reply(
            settings,
            ReplyEmoteCategory::Invalid,
            msg::not_found(identifier),
        );
        sender.reply(reply_to, reply).await;
        return;
    };

    let flight = &state.flights[idx];
    if flight.tracked_by_id != requested_by_id && !is_mod {
        sender
            .reply(
                reply_to,
                error_reply(settings, ReplyEmoteCategory::Denied, msg::UNTRACK_DENIED),
            )
            .await;
        return;
    }

    let name = remove_flight_at(state, idx, data_dir, requested_by, clock).await;
    sender.reply(reply_to, msg::untracked(name)).await;
}

/// Look up and apply the schedule of a flight tracked by date.
async fn lookup_schedule<P: AdsbProvider>(
    flight: &mut TrackedFlight,
    date: Date,
    provider: &P,
    now: Timestamp,
) -> Option<AviationstackFlightMetadata> {
    let result = provider
        .get_flight_on(&flight.identifier, flight.callsign.as_deref(), date)
        .await;
    flight.schedule_checked_at = Some(now);
    let (outcome, metadata) = match result {
        Ok(Some(metadata)) => (
            DebugHttpOutcome::success("aviationstack", "flight_metadata"),
            Some(metadata),
        ),
        Ok(None) => (
            DebugHttpOutcome::miss("aviationstack", "flight_metadata"),
            None,
        ),
        Err(e) => {
            crate::log_handled!(warn, e, identifier = %flight.identifier, "Aviationstack schedule lookup failed");
            (
                DebugHttpOutcome::error("aviationstack", "flight_metadata"),
                None,
            )
        }
    };
    FlightTrackerDebugEvent::aviationstack_metadata(
        &flight.identifier,
        flight.callsign.as_deref(),
        outcome,
        metadata.as_ref(),
    )
    .emit();
    if let Some(metadata) = &metadata {
        apply_aviationstack_metadata(flight, metadata.clone());
    }
    metadata
}

/// Whether the flight has arrived. Aviationstack does not always report an
/// arrival, so one hours past its expected arrival counts too.
fn is_over(metadata: &AviationstackFlightMetadata, now: Timestamp) -> bool {
    match metadata.arrival_actual {
        Some(arrival) => arrival <= now,
        None => metadata
            .arrival_estimated
            .or(metadata.arrival_scheduled)
            .is_some_and(|arrival| arrival + SignedDuration::from_hours(4) <= now),
    }
}

fn is_arrival(emit: &Emit) -> bool {
    matches!(emit, Emit::Descent | Emit::Approach | Emit::Landing { .. })
}

/// The chat line for `emit`. It mentions an owner who asked for it at the start
/// of the arrival, at landing, and when tracking ends before a landing, since
/// no landing line will follow then.
fn announcement(flight: &TrackedFlight, emit: &Emit, now: Timestamp) -> String {
    let line = format_emit(flight, emit, now);
    let mention = flight.ping_owner
        && match emit {
            Emit::Descent | Emit::Approach => !flight.arrival_announced,
            Emit::Landing { .. } | Emit::PendingExpired => true,
            // On the ground after an arrival: it has landed.
            Emit::TrackingLost => {
                !(flight.arrival_announced && flight.phase == FlightPhase::Ground)
            }
            _ => false,
        };
    if mention {
        format::msg::owner_ping(&flight.tracked_by, line)
    } else {
        line
    }
}

/// On the `!track` initial poll: if the flight has a callsign and no route yet,
/// resolve it. Keyed on `flight.callsign` so it covers both a callsign the Seed
/// just resolved (hex track) and one known from the request.
async fn resolve_route_if_needed(
    flight: &mut TrackedFlight,
    aviation_client: &AviationClient,
    now: Timestamp,
) {
    if flight.route.is_none()
        && let Some(callsign) = flight.callsign.clone()
    {
        let outcome = fetch_route(aviation_client, &callsign).await;
        for event in apply_route_outcome(flight, &callsign, outcome, now) {
            event.emit();
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "poll cycle threads shared tracker dependencies, command input, and lifecycle"
)]
pub(crate) async fn try_poll_all_flights_with_commands<T, L, P>(
    state: &mut FlightTrackerState,
    sender: &Arc<ChatSender<T, L>>,
    channel: &str,
    aviation_client: &P,
    data_dir: &Path,
    clock: &dyn Clock,
    mut cmd_rx: Option<&mut mpsc::Receiver<TrackerCommand>>,
    lifecycle: &Lifecycle,
) -> Result<Option<Vec<TrackerCommand>>, JoinError>
where
    T: Transport,
    L: LoginCredentials,
    P: AdsbProvider + Clone + Send + Sync + 'static,
{
    let now = clock.now_utc();
    let mut changed = false;
    let mut removals: Vec<FlightIdentifier> = Vec::new();
    let mut messages: Vec<String> = Vec::new();
    let mut deferred_commands = Vec::new();

    for flight in &mut state.flights {
        let Some(date) = awaited_date(flight) else {
            continue;
        };
        if poll_readiness(flight, now) != PollReadiness::Due {
            continue;
        }
        tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return Ok(None),
            _ = lookup_schedule(flight, date, aviation_client, now) => {}
        }
        changed = true;
    }

    let mut poll_tasks: TaskGroup<PollAttempt> = TaskGroup::new(lifecycle, "flight poll children");
    let mut fetch_results: Vec<PollAttempt> = Vec::new();

    let mut start_delay = std::time::Duration::ZERO;
    for (child_index, flight) in state.flights.iter().enumerate() {
        let readiness = poll_readiness(flight, now);
        match poll_plan(flight, readiness, now) {
            PollPlan::Skip => continue,
            PollPlan::Apply(update) => {
                let identifier = flight.identifier.clone();
                for event in &update.debug {
                    event.emit();
                }
                debug_assert!(
                    update.followups.is_empty(),
                    "Pending Expired must not queue Route Resolution"
                );
                for emit in &update.emits {
                    messages.push(announcement(flight, emit, now));
                }
                if let Some(reason) = update.removal {
                    match reason {
                        RemovalReason::PendingExpired => {
                            info!(
                                identifier = %identifier,
                                "Removing pending flight: ADS-B never appeared"
                            );
                        }
                        RemovalReason::TrackingLost { secs } => {
                            info!(
                                identifier = %identifier,
                                "Removing flight: tracking lost for {secs}s"
                            );
                        }
                    }
                    removals.push(identifier);
                }
                changed = true;
                continue;
            }
            PollPlan::Due => {}
        }

        let ac = aviation_client.clone();
        let id = flight.identifier.clone();
        let plan = plan_adsb_lookup(flight);
        let spacing = POLL_SPACING * plan.max_requests();
        let cancellation = poll_tasks.cancellation_token();
        poll_tasks
            .spawn(
                format!("poll-{child_index}"),
                poll_child(cancellation, start_delay, id, plan, ac)
                    // Spawned tasks start detached; keep their HTTP spans under
                    // the caller's `tracker.poll_cycle`.
                    .in_current_span(),
            )
            .await;
        start_delay += spacing;
    }

    let child_cancellation = poll_tasks.cancellation_token();
    let (completions, poll_cancelled) = if let Some(cmd_rx) = cmd_rx.as_mut() {
        let mut command_channel_open = true;
        let mut join_all = Box::pin(poll_tasks.join_all());
        loop {
            enum JoinWait {
                Completed(Vec<TaskCompletion<PollAttempt>>),
                Cancelled,
            }
            let completed = tokio::select! {
                biased;
                _ = lifecycle.wait_for_cancellation() => JoinWait::Cancelled,
                completions = &mut join_all => JoinWait::Completed(completions),
                cmd = cmd_rx.recv(), if command_channel_open => {
                    match cmd {
                        Some(cmd) => {
                            if let Some(deferred) = process_latency_sensitive_command(
                                cmd,
                                state,
                                data_dir,
                                clock,
                            )
                            .await
                            {
                                deferred_commands.push(deferred);
                            }
                            continue;
                        }
                        None => {
                            command_channel_open = false;
                            continue;
                        }
                    }
                }
            };
            match completed {
                JoinWait::Completed(completions) => break (completions, false),
                JoinWait::Cancelled => {
                    child_cancellation.cancel();
                    break (join_all.await, true);
                }
            }
        }
    } else {
        let mut join_all = Box::pin(poll_tasks.join_all());
        let completed = tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => None,
            completions = &mut join_all => Some(completions),
        };
        match completed {
            Some(completions) => (completions, false),
            None => {
                child_cancellation.cancel();
                (join_all.await, true)
            }
        }
    };

    // Join errors win even when cancellation was observed, so a panicking
    // provider child still faults the parent task.
    fetch_results.extend(collect_poll_results(completions)?);
    if poll_cancelled {
        return Ok(None);
    }

    for attempt in fetch_results {
        let Some((identifier, observation)) = attempt else {
            continue;
        };
        answer_queued_snapshots(&mut cmd_rx, state, clock, &mut deferred_commands);

        let Some(idx) = find_index_by_identifier(&state.flights, &identifier) else {
            continue;
        };

        // A route lookup can outlast the drain window. Nothing of this cycle is
        // saved or announced yet, so the next start repeats it.
        let update = tokio::select! {
            biased;
            update = complete_poll_cycle(
                &mut state.flights[idx],
                observation,
                now,
                aviation_client,
            ) => update,
            _ = lifecycle.wait_for_cancellation() => return Ok(None),
        };
        let Some(update) = update else {
            continue;
        };
        changed = true;

        for event in &update.debug {
            event.emit();
        }
        debug_assert!(
            update.followups.is_empty(),
            "Poll Cycle must resolve Route Resolution followups"
        );

        for emit in &update.emits {
            let flight = &mut state.flights[idx];
            messages.push(announcement(flight, emit, now));
            flight.arrival_announced |= is_arrival(emit);
        }

        if let Some(reason) = update.removal {
            match reason {
                RemovalReason::TrackingLost { secs } => {
                    info!(identifier = %identifier, "Removing flight: tracking lost for {secs}s");
                }
                RemovalReason::PendingExpired => {
                    info!(
                        identifier = %identifier,
                        "Removing pending flight: ADS-B never appeared"
                    );
                }
            }
            removals.push(identifier.clone());
        }
    }

    for identifier in removals {
        if let Some(idx) = find_index_by_identifier(&state.flights, &identifier) {
            state.flights.remove(idx);
            changed = true;
        }
    }

    answer_queued_snapshots(&mut cmd_rx, state, clock, &mut deferred_commands);

    // Save before announcing so a restart after the say cannot re-emit the
    // same phase change.
    if changed || state.unsaved {
        save_tracker_state(data_dir, state).await;
    }

    for msg in messages {
        sender.say(channel.to_string(), msg).await;
    }

    Ok(Some(deferred_commands))
}

type PollAttempt = Option<(FlightIdentifier, Observation)>;

/// One poll child. Cancellation drops an in-flight provider request too: the
/// child has no side effects (results are applied by the parent), and one
/// fetch can take 2 × `POLL_TIMEOUT`, longer than the shutdown drain.
/// `start_delay` spaces out the children of one sweep.
async fn poll_child<P: AdsbProvider>(
    cancellation: tokio_util::sync::CancellationToken,
    start_delay: std::time::Duration,
    id: FlightIdentifier,
    plan: AdsbLookup,
    provider: P,
) -> PollAttempt {
    cancellation
        .run_until_cancelled(async {
            tokio::time::sleep(start_delay).await;
            fetch_observation(plan, &provider).await
        })
        .await
        .map(|observation| (id, observation))
}

fn collect_poll_results(
    completions: Vec<TaskCompletion<PollAttempt>>,
) -> Result<Vec<PollAttempt>, JoinError> {
    completions
        .into_iter()
        .map(TaskCompletion::into_result)
        .collect()
}

#[cfg(test)]
mod poll_task_group_tests {
    use super::{AdsbLookup, collect_poll_results, poll_child};
    use crate::aviation::tracker::FlightIdentifier;
    use crate::lifecycle::{Lifecycle, TaskGroup};

    /// Never answers, like an upstream that hangs until the request timeout.
    struct HangingAdsb;

    #[async_trait::async_trait]
    impl crate::aviation::AdsbProvider for HangingAdsb {
        async fn get_aircraft_by_hex(
            &self,
            _hex: &str,
        ) -> eyre::Result<Option<crate::aviation::NearbyAircraft>> {
            std::future::pending().await
        }
        async fn get_aircraft_by_callsign(
            &self,
            _callsign: &str,
            _preferred_hex: Option<&str>,
        ) -> eyre::Result<Option<crate::aviation::NearbyAircraft>> {
            std::future::pending().await
        }
        async fn get_flight_route(
            &self,
            _callsign: &str,
        ) -> eyre::Result<Option<crate::aviation::types::FlightRoute>> {
            std::future::pending().await
        }
        async fn resolve_callsign(&self, input: &str) -> String {
            input.to_owned()
        }
        fn aviationstack_enabled(&self) -> bool {
            false
        }
    }

    /// Shutdown drains for 5 s while one fetch can take 20 s; a started
    /// request must stop on cancellation instead of running to its timeout.
    #[tokio::test]
    async fn cancellation_stops_an_in_flight_provider_request() {
        let cancellation = tokio_util::sync::CancellationToken::new();
        let child = tokio::spawn(poll_child(
            cancellation.clone(),
            std::time::Duration::ZERO,
            FlightIdentifier::Callsign("DLH1".to_owned()),
            AdsbLookup::Hex {
                hex: "3c6444".to_owned(),
            },
            HangingAdsb,
        ));
        tokio::task::yield_now().await;
        cancellation.cancel();

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), child)
            .await
            .expect("cancelled child must return well before POLL_TIMEOUT")
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn nested_poll_join_error_is_not_discarded() {
        let lifecycle = Lifecycle::new();
        let mut group = TaskGroup::new(&lifecycle, "test flight poll children");
        group
            .spawn("poll-0", async { panic!("provider child failed") })
            .await;

        let source = collect_poll_results(group.join_all().await)
            .expect_err("a child panic must be propagated to the flight tracker parent");

        assert!(source.is_panic());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aviation::tracker::advance::Emit;
    use crate::aviation::tracker::test_support::{dt, tracked_flight};
    use crate::util::clock::SystemClock;

    /// Losing the signal means "landed unseen" before a landing line, and
    /// nothing after one.
    #[test]
    fn arrival_ping_is_sent_once_per_step_and_not_after_landing() {
        let landing = Emit::Landing {
            takeoff_at: None,
            elsewhere: None,
        };
        for (phase, arrival_announced, emit, pinged) in [
            (FlightPhase::Descent, false, Emit::Descent, true),
            (FlightPhase::Approach, false, Emit::Approach, true),
            (FlightPhase::Approach, true, Emit::Approach, false),
            (FlightPhase::Ground, true, landing, true),
            (FlightPhase::Cruise, false, Emit::TrackingLost, true),
            (FlightPhase::Approach, true, Emit::TrackingLost, true),
            (FlightPhase::Ground, true, Emit::TrackingLost, false),
            (FlightPhase::Cruise, false, Emit::Cruise, false),
        ] {
            let mut flight = TrackedFlight {
                phase,
                arrival_announced,
                ping_owner: true,
                ..tracked_flight()
            };
            let now = dt("2026-04-18T12:00:00Z");
            let line = announcement(&flight, &emit, now);
            assert_eq!(line.starts_with("@alice "), pinged, "{line}");
            flight.ping_owner = false;
            assert!(!announcement(&flight, &emit, now).contains("@alice"));
        }
    }

    /// DLH456, and LH123 on an aircraft that still transmits `DLH456`.
    fn flight_on_the_aircraft_of_another() -> FlightTrackerState {
        let flight = |callsign: &str, observed: Option<&str>| TrackedFlight {
            identifier: FlightIdentifier::Callsign(callsign.to_owned()),
            callsign: Some(callsign.to_owned()),
            alias_callsigns: Vec::new(),
            observed_callsign: observed.map(str::to_owned),
            ..tracked_flight()
        };
        FlightTrackerState {
            flights: vec![flight("DLH123", Some("DLH456")), flight("DLH456", None)],
            ..FlightTrackerState::default()
        }
    }

    /// Two mods delete the same dashboard row.
    #[tokio::test]
    async fn a_repeated_dashboard_delete_leaves_other_flights_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = flight_on_the_aircraft_of_another();
        for expected in [Some("DLH456"), None] {
            let (reply, removed) = tokio::sync::oneshot::channel();
            let command = TrackerCommand::DeleteFromWeb {
                identifier: "DLH456".to_owned(),
                reply,
            };
            process_latency_sensitive_command(command, &mut state, dir.path(), &SystemClock).await;
            assert_eq!(removed.await.unwrap().as_deref(), expected);
        }
        assert_eq!(state.flights.len(), 1);
    }

    /// Aurora tells the viewer which flight it was.
    #[tokio::test]
    async fn a_ping_change_names_the_flight_that_was_changed() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = flight_on_the_aircraft_of_another();
        for (query, expected) in [("LH456", "LH456"), ("DLH456", "DLH123")] {
            let (reply, changed) = tokio::sync::oneshot::channel();
            let command = TrackerCommand::SetArrivalPing {
                identifier: query.to_owned(),
                requested_by_id: state.flights[0].tracked_by_id.clone(),
                ping: true,
                reply,
            };
            process_latency_sensitive_command(command, &mut state, dir.path(), &SystemClock).await;
            assert_eq!(changed.await.unwrap().ok().as_deref(), Some(expected));
            // Only the aircraft that transmits `DLH456` is left.
            state.flights.truncate(1);
        }
        assert!(state.flights[0].ping_owner);
    }

    #[test]
    fn flight_info_cache_hits_by_metadata_alias_until_expiry() {
        let now = dt("2026-04-18T12:00:00Z");
        let mut state = FlightTrackerState::default();
        let metadata = AviationstackFlightMetadata {
            flight_iata: Some("AF1234".into()),
            flight_icao: Some("KLM1234".into()),
            // Arrival already passed but not reported landed: still cached.
            arrival_scheduled: Some(dt("2026-04-18T02:00:00Z")),
            ..AviationstackFlightMetadata::default()
        };
        upsert_flight_info_cache(&mut state, &["AF1234".to_string()], Some(metadata), now);

        let later = now + SignedDuration::from_hours(1);
        assert!(cached_flight_info(&state, &["KLM1234".to_string()], later).is_some());
        assert!(!prune_flight_info_cache(&mut state, later));
        assert!(prune_flight_info_cache(
            &mut state,
            now + SignedDuration::from_hours(5)
        ));
        assert!(state.flight_info_cache.is_empty());
    }
}
