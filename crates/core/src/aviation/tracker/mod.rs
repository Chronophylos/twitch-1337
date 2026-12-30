//! Long-running flight tracker task. Commands reach it as `TrackerCommand`s
//! over an mpsc channel; the poll interval adapts (30/60/120 s) to the phase
//! mix of the tracked flights.

pub(crate) mod advance;
pub mod commands;
pub(crate) mod decision_event;
pub(crate) mod divert;
pub mod format;
pub(crate) mod loop_run;
pub(crate) mod metadata;
pub(crate) mod phase;
pub(crate) mod poll_cycle;
pub(crate) mod poll_decision;
pub(crate) mod schedule;
pub(crate) mod state;
#[cfg(test)]
pub(crate) mod test_support;

use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tokio::time::Duration;

use crate::aviation::AviationstackFlightMetadata;
use crate::twitch::chat_sender::ReplyTo;

pub use loop_run::run_flight_tracker;

/// User-facing wording for this module.
pub mod msg {
    pub const EMPTY_IDENTIFIER: &str = "Identifier darf nicht leer sein";
    pub const INVALID_IDENTIFIER: &str = "Ungültiges callsign/hex";
}

/// Maximum number of simultaneously tracked flights. With [`POLL_SPACING`] a
/// sweep over all of them must fit into [`POLL_FAST`] once each is polled by hex.
pub const MAX_TRACKED_FLIGHTS: usize = 24;

/// Maximum number of flights a single user can track.
pub const MAX_FLIGHTS_PER_USER: usize = 6;

/// Most flights that may sit pending on ADS-B with no Aviationstack schedule
/// (each holds its slot up to 24 h), so unknown callsigns cannot fill every
/// slot.
pub const MAX_PENDING_UNKNOWN_FLIGHTS: usize = MAX_TRACKED_FLIGHTS / 2;

/// Most pending-unknown flights a single user can hold.
pub const MAX_PENDING_UNKNOWN_PER_USER: usize = 1;

/// No data threshold before declaring tracking lost.
pub const TRACKING_LOST_THRESHOLD: Duration = Duration::from_secs(300);
/// Time without a signal before a flight is removed, or enters a Signal Gap if
/// it is still expected to be in the air.
pub const TRACKING_LOST_REMOVAL: Duration = Duration::from_secs(1800);
/// Longest Signal Gap of a cruising flight whose arrival cannot be estimated.
pub(crate) const SIGNAL_GAP_MAX_UNKNOWN: SignedDuration = SignedDuration::from_hours(6);
/// Slowest ground speed used to estimate the arrival, so a sample from the
/// takeoff does not stretch it by many hours.
pub(crate) const MIN_ARRIVAL_ESTIMATE_SPEED_KTS: f64 = 250.0;

pub const POLL_FAST: Duration = Duration::from_secs(30);
pub const POLL_NORMAL: Duration = Duration::from_secs(60);
pub const POLL_SLOW: Duration = Duration::from_secs(120);
/// Gap between the requests of one sweep: adsb.fi allows one request per second
/// and answers a burst with 429, which parks it.
pub(crate) const POLL_SPACING: Duration = Duration::from_secs(1);
/// Timeout for a single live ADS-B lookup.
pub const POLL_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for adsbdb route fetch.
pub(crate) const ROUTE_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Wait before a Route Resolution that failed is tried again. The sweep waits
/// for each lookup in turn, so retrying on every poll would stall it for as
/// long as adsbdb is down.
pub(crate) const ROUTE_RETRY_INTERVAL: SignedDuration = SignedDuration::from_mins(10);

/// Identifies a flight either by callsign or ICAO24 hex code.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum FlightIdentifier {
    Callsign(String),
    Hex(String),
}

impl FlightIdentifier {
    /// Parse user input into a FlightIdentifier.
    ///
    /// IATA flight numbers (`DE1513`, `AF1234`, `U21234`) take precedence over
    /// the six-character ICAO24 hex rule when an all-letter airline code makes
    /// both apply — the user means a flight, and `!track` resolves it to the
    /// operating ICAO callsign. Such inputs are stored as callsigns.
    ///
    /// Remaining 6-character all-hex-digit strings are ICAO24 hex codes, also
    /// when they start with an airline code that contains a digit (`B61234`):
    /// `!track` asks ADS-B which one is meant, see [`Self::flight_reading`].
    /// Everything else is treated as a callsign and must be ASCII alphanumeric
    /// with length 1..=8 (ICAO callsigns are at most 8 chars). Rejects path
    /// separators and other characters that would let user input forge URL
    /// segments when interpolated into ADS-B aggregator endpoints.
    pub fn parse(input: &str) -> eyre::Result<Self> {
        let input = input.trim().to_uppercase();
        if input.is_empty() {
            eyre::bail!(msg::EMPTY_IDENTIFIER);
        }
        let letter_code = !input.bytes().take(2).any(|b| b.is_ascii_digit());
        if Self::is_valid_icao24_hex(&input)
            && !(letter_code && crate::aviation::is_iata_flight_number(&input))
        {
            return Ok(FlightIdentifier::Hex(input));
        }
        if !Self::is_valid_callsign(&input) {
            eyre::bail!(msg::INVALID_IDENTIFIER);
        }
        Ok(FlightIdentifier::Callsign(input))
    }

    /// The flight number this hex may also be (`A31234`: Aegean 1234).
    pub(crate) fn flight_reading(&self) -> Option<Self> {
        match self {
            Self::Hex(s) if crate::aviation::is_iata_flight_number(s) => {
                Some(Self::Callsign(s.clone()))
            }
            _ => None,
        }
    }

    pub(crate) fn is_valid_icao24_hex(value: &str) -> bool {
        value.len() == 6 && value.chars().all(|c| c.is_ascii_hexdigit())
    }

    /// ICAO callsign charset: ASCII alphanumeric, 1..=8 chars. Anything else
    /// (path separators, `?`, `#`, `%`) could forge URL segments when the
    /// value is interpolated into an upstream endpoint, so every callsign
    /// that reaches an ADS-B or adsbdb URL must pass this check, whether it
    /// came from chat or from a feed.
    pub(crate) fn is_valid_callsign(value: &str) -> bool {
        (1..=8).contains(&value.len()) && value.chars().all(|c| c.is_ascii_alphanumeric())
    }

    /// Returns the display string (the callsign or hex value).
    pub fn as_str(&self) -> &str {
        match self {
            FlightIdentifier::Callsign(s) | FlightIdentifier::Hex(s) => s,
        }
    }
}

impl std::fmt::Display for FlightIdentifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Detected flight phase.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum FlightPhase {
    Unknown,
    Ground,
    Takeoff,
    Climb,
    Cruise,
    Descent,
    Approach,
    Landing,
}

/// Where the currently stored ICAO24 hex came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HexSource {
    UserInput,
    AviationStack,
    Adsb,
}

/// How confidently the observed ADS-B aircraft matches the requested target flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TargetConfirmation {
    #[default]
    Pending,
    AircraftVisible,
    ConfirmedByCallsign,
    InferredByAssignedHex,
}

impl TargetConfirmation {
    pub(crate) fn is_target_confirmed(self) -> bool {
        matches!(
            self,
            TargetConfirmation::ConfirmedByCallsign | TargetConfirmation::InferredByAssignedHex
        )
    }
}

impl std::fmt::Display for FlightPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlightPhase::Unknown => write!(f, "Unknown"),
            FlightPhase::Ground => write!(f, "Ground"),
            FlightPhase::Takeoff => write!(f, "Takeoff"),
            FlightPhase::Climb => write!(f, "Climb"),
            FlightPhase::Cruise => write!(f, "Cruise"),
            FlightPhase::Descent => write!(f, "Descent"),
            FlightPhase::Approach => write!(f, "Approach"),
            FlightPhase::Landing => write!(f, "Landing"),
        }
    }
}

impl FlightPhase {
    /// Every phase, for metrics that must report empty phases as 0.
    pub(crate) const ALL: [Self; 8] = [
        Self::Unknown,
        Self::Ground,
        Self::Takeoff,
        Self::Climb,
        Self::Cruise,
        Self::Descent,
        Self::Approach,
        Self::Landing,
    ];

    /// `aviation.flight.phase` value.
    pub(crate) fn label(self) -> &'static str {
        match self {
            FlightPhase::Unknown => "unknown",
            FlightPhase::Ground => "ground",
            FlightPhase::Takeoff => "takeoff",
            FlightPhase::Climb => "climb",
            FlightPhase::Cruise => "cruise",
            FlightPhase::Descent => "descent",
            FlightPhase::Approach => "approach",
            FlightPhase::Landing => "landing",
        }
    }
}

/// State of a single tracked flight.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedFlight {
    pub identifier: FlightIdentifier,
    pub callsign: Option<String>,
    #[serde(default)]
    pub alias_callsigns: Vec<String>,
    pub hex: Option<String>,
    #[serde(default)]
    pub hex_source: Option<HexSource>,
    #[serde(default)]
    pub observed_callsign: Option<String>,
    #[serde(default)]
    pub target_confirmation: TargetConfirmation,
    pub phase: FlightPhase,
    pub route: Option<(String, String)>,
    pub aircraft_type: Option<String>,

    pub altitude_ft: Option<i64>,
    pub vertical_rate_fpm: Option<i64>,
    pub ground_speed_kts: Option<f64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub squawk: Option<String>,

    /// Owner login at track time; display snapshot only (ADR-0021).
    pub tracked_by: String,
    /// Owner user id; ownership and per-user caps compare this.
    #[serde(default)]
    pub tracked_by_id: String,
    pub tracked_at: Timestamp,
    pub last_seen: Option<Timestamp>,
    /// Last poll in which the assigned aircraft was visible on ADS-B; drives the
    /// tracking-lost removal timer. Distinct from `last_seen`, which is the last
    /// *target-confirmed* sighting and drives confirmation decay.
    #[serde(default)]
    pub last_visible_at: Option<Timestamp>,
    pub last_phase_change: Option<Timestamp>,
    pub polls_since_change: u32,
    #[serde(default)]
    pub takeoff_at: Option<Timestamp>,
    #[serde(default)]
    pub aviationstack_checked: bool,
    #[serde(default)]
    pub scheduled_departure_at: Option<Timestamp>,
    #[serde(default)]
    pub last_adsb_poll_at: Option<Timestamp>,
    /// Requested departure date, local to the departure airport. Until the
    /// schedule for that day is known, the flight is not looked up on ADS-B:
    /// the same number flies on other days too.
    #[serde(default)]
    pub flight_date: Option<Date>,
    /// Last schedule lookup for `flight_date`, whatever its outcome.
    #[serde(default)]
    pub schedule_checked_at: Option<Timestamp>,
    /// The owner asked to be mentioned at arrival.
    #[serde(default)]
    pub ping_owner: bool,
    /// Descent, approach or landing was already announced.
    #[serde(default)]
    pub arrival_announced: bool,
    /// Earliest arrival by distance and speed at the last confirmed airborne
    /// position; bounds how long a Signal Gap may last.
    #[serde(default)]
    pub expected_arrival_at: Option<Timestamp>,
    /// In a Signal Gap: announced, and no confirmed sighting since.
    #[serde(default)]
    pub signal_gap: bool,
    /// How long ADS-B has answered without this aircraft since it was last
    /// visible. Time without an answer (outage, restart) does not count.
    #[serde(default)]
    pub absent_secs: i64,

    /// Divert Watch state. Not persisted: a restart starts the watch fresh,
    /// so it can never cause an alert.
    #[serde(skip)]
    pub divert: divert::DivertWatch,

    #[serde(default)]
    pub dest_lat: Option<f64>,
    #[serde(default)]
    pub dest_lon: Option<f64>,
    /// Last Route Resolution that ended in an error or timeout; cleared by any
    /// other outcome.
    #[serde(default)]
    pub route_failed_at: Option<Timestamp>,
}

/// Bump when [`AviationstackFlightMetadata`] shape/semantics change so persisted
/// `flight_info_cache` entries from older builds are ignored and refetched.
///
/// v1 (default for missing field): pre-timezone-reinterpretation cache. Those
/// entries store local wall times as UTC and omit `*_timezone`, which made
/// `!track` keep saying `Status: scheduled` after the timezone fix shipped.
pub const FLIGHT_INFO_CACHE_VERSION: u32 = 3;

/// Persisted AviationStack lookup result, so `!track` does not pay for the
/// same flight twice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedFlightInfo {
    pub aliases: Vec<String>,
    pub flight_date: Option<String>,
    pub metadata: Option<AviationstackFlightMetadata>,
    pub cached_at: Timestamp,
    pub expires_at: Timestamp,
    #[serde(default)]
    pub cache_version: u32,
}

impl CachedFlightInfo {
    pub(crate) fn is_expired(&self, now: Timestamp) -> bool {
        self.expires_at <= now
    }

    pub(crate) fn is_current(&self) -> bool {
        self.cache_version >= FLIGHT_INFO_CACHE_VERSION
    }

    pub(crate) fn matches_any_alias(&self, aliases: &[String]) -> bool {
        aliases.iter().any(|alias| {
            self.aliases
                .iter()
                .any(|cached| cached.eq_ignore_ascii_case(alias))
        })
    }
}

/// Persisted state of all tracked flights.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FlightTrackerState {
    pub flights: Vec<TrackedFlight>,
    #[serde(default)]
    pub flight_info_cache: Vec<CachedFlightInfo>,
    /// The last write failed, so the file lacks changes made since.
    #[serde(skip)]
    pub unsaved: bool,
}

/// Read projection of [`TrackedFlight`] for the web dashboard and Aurora.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct TrackedFlightView {
    pub identifier: String,
    pub callsign: Option<String>,
    pub owner_login: String,
    pub phase: String,
    pub altitude_ft: Option<i64>,
    pub ground_speed_kts: Option<f64>,
    pub last_seen_secs_ago: Option<u64>,
    /// Callsign or hex as it was asked for, e.g. `LH400` for `DLH400`.
    pub requested: String,
    pub route: Option<(String, String)>,
    pub flight_date: Option<Date>,
    /// Serialized as Berlin time, `YYYY-MM-DD HH:MM`.
    #[serde(serialize_with = "serialize_berlin")]
    pub scheduled_departure: Option<Timestamp>,
    pub arrival_ping: bool,
    /// The schedule for `flight_date` was looked up at least once.
    #[serde(skip)]
    pub schedule_checked: bool,
    #[serde(skip)]
    pub expected_arrival: Option<Timestamp>,
    #[serde(skip)]
    pub arrival: ArrivalProgress,
}

/// What chat already heard about a flight's arrival, so what an Arrival Ping
/// is still for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArrivalProgress {
    #[default]
    Ahead,
    /// Descent or approach was announced.
    Announced,
    Landed,
}

fn serialize_berlin<S: serde::Serializer>(
    at: &Option<Timestamp>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    at.map(|at| {
        crate::util::to_berlin(at)
            .strftime("%Y-%m-%d %H:%M")
            .to_string()
    })
    .serialize(serializer)
}

/// Converts the tracked flights in `state` into a snapshot of [`TrackedFlightView`]s.
pub fn build_flight_view(state: &FlightTrackerState, now: Timestamp) -> Vec<TrackedFlightView> {
    state
        .flights
        .iter()
        .map(|f| TrackedFlightView {
            identifier: f
                .callsign
                .clone()
                .or_else(|| f.hex.clone())
                .unwrap_or_else(|| format!("{}", f.identifier)),
            callsign: f.callsign.clone(),
            owner_login: f.tracked_by.clone(),
            phase: if f.target_confirmation == TargetConfirmation::AircraftVisible {
                "AircraftVisible".to_string()
            } else {
                format!("{}", f.phase)
            },
            altitude_ft: f.altitude_ft,
            ground_speed_kts: f.ground_speed_kts,
            last_seen_secs_ago: f
                .last_seen
                .map(|seen| now.duration_since(seen).as_secs().max(0) as u64),
            requested: f.identifier.to_string(),
            route: f.route.clone(),
            flight_date: f.flight_date,
            scheduled_departure: f.scheduled_departure_at,
            arrival_ping: f.ping_owner,
            schedule_checked: f.schedule_checked_at.is_some(),
            expected_arrival: f.expected_arrival_at,
            arrival: match (f.arrival_announced, f.phase) {
                (false, _) => ArrivalProgress::Ahead,
                (true, FlightPhase::Ground) => ArrivalProgress::Landed,
                (true, _) => ArrivalProgress::Announced,
            },
        })
        .collect()
}

/// Why an Arrival Ping was not changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArrivalPingError {
    NotTracked,
    NotOwner,
}

/// Commands sent from chat command handlers to the flight tracker task.
pub enum TrackerCommand {
    Track {
        identifier: FlightIdentifier,
        /// Departure date; `None` tracks the current flight.
        date: Option<Date>,
        /// Mention the owner at arrival.
        ping: bool,
        requested_by: String,
        requested_by_id: String,
        reply_to: ReplyTo,
    },
    Untrack {
        identifier: String,
        requested_by: String,
        requested_by_id: String,
        is_mod: bool,
        reply_to: ReplyTo,
    },
    Snapshot {
        reply: tokio::sync::oneshot::Sender<Vec<TrackedFlightView>>,
    },
    DeleteFromWeb {
        identifier: String,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    /// Switch the Arrival Ping of a flight `requested_by_id` owns.
    /// The answer names that flight: `identifier`, unless only its aircraft transmits it.
    SetArrivalPing {
        identifier: String,
        requested_by_id: String,
        ping: bool,
        reply: tokio::sync::oneshot::Sender<Result<String, ArrivalPingError>>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aviation::tracker::{
        metadata::apply_aviationstack_metadata,
        phase::{CRUISE_STABLE_POLLS, detect_phase},
        state::clear_pending_callsign_hexes,
        test_support::{dt, pending_flight},
    };
    use crate::aviation::{AltBaro, AviationstackFlightMetadata, NearbyAircraft};

    fn tracked_flight_with(phase: FlightPhase, polls_since_change: u32) -> TrackedFlight {
        TrackedFlight {
            phase,
            polls_since_change,
            ..pending_flight()
        }
    }

    #[test]
    fn flight_info_cache_version_defaults_stale_and_rejects_pre_timezone_entries() {
        let legacy = r#"(
            aliases: ["TK751"],
            flight_date: Some("2026-07-19"),
            metadata: None,
            cached_at: "2026-07-19T07:13:08Z",
            expires_at: "2026-07-19T17:30:00Z",
        )"#;
        let entry: CachedFlightInfo = ron::from_str(legacy).unwrap();
        assert_eq!(entry.cache_version, 0);
        assert!(!entry.is_current());

        let current = CachedFlightInfo {
            aliases: vec!["TK751".into()],
            flight_date: Some("2026-07-19".into()),
            metadata: None,
            cached_at: dt("2026-07-19T07:13:08Z"),
            expires_at: dt("2026-07-19T17:30:00Z"),
            cache_version: FLIGHT_INFO_CACHE_VERSION,
        };
        assert!(current.is_current());
    }

    #[test]
    fn clear_pending_callsign_hexes_drops_untrusted_hex_only_before_adsb_seen() {
        let mut pending_callsign = pending_flight();
        pending_callsign.hex = Some("48C2A2".to_string());

        let mut aviationstack_pending = pending_flight();
        aviationstack_pending.hex = Some("4CA87D".to_string());
        aviationstack_pending.hex_source = Some(HexSource::AviationStack);

        let mut live_callsign = pending_flight();
        live_callsign.hex = Some("3C6589".to_string());
        live_callsign.last_seen = Some(dt("2026-04-18T11:00:00Z"));

        let mut pending_hex_identifier = pending_flight();
        pending_hex_identifier.identifier = FlightIdentifier::Hex("48C2A2".to_string());
        pending_hex_identifier.hex = Some("48C2A2".to_string());

        let mut state = FlightTrackerState {
            flights: vec![
                pending_callsign,
                aviationstack_pending,
                live_callsign,
                pending_hex_identifier,
            ],
            flight_info_cache: Vec::new(),
            unsaved: false,
        };

        assert_eq!(clear_pending_callsign_hexes(&mut state), 1);
        assert_eq!(state.flights[0].hex, None);
        assert_eq!(state.flights[0].hex_source, None);
        assert_eq!(state.flights[1].hex.as_deref(), Some("4CA87D"));
        assert_eq!(state.flights[2].hex.as_deref(), Some("3C6589"));
        assert_eq!(state.flights[3].hex.as_deref(), Some("48C2A2"));
    }

    fn aircraft_at(altitude_ft: i64, baro_rate: i64) -> NearbyAircraft {
        NearbyAircraft {
            hex: Some("4952c3".to_string()),
            flight: Some("TAP247".to_string()),
            r: None,
            t: Some("A339".to_string()),
            alt_baro: Some(AltBaro::Feet(altitude_ft)),
            lat: Some(38.0),
            lon: Some(-30.0),
            gs: Some(450.0),
            baro_rate: Some(baro_rate),
            geom_rate: None,
            squawk: Some("1000".to_string()),
            nav_modes: None,
            rssi: None,
            seen_pos: None,
        }
    }

    fn metadata() -> AviationstackFlightMetadata {
        AviationstackFlightMetadata::default()
    }

    #[test]
    fn aviationstack_metadata_sets_route_and_actual_runway_takeoff() {
        let mut flight = pending_flight();
        let mut m = metadata();
        m.departure_iata = Some("fra".to_string());
        m.arrival_iata = Some("muc".to_string());
        m.departure_scheduled = Some(dt("2026-04-18T09:45:00Z"));
        m.departure_actual = Some(dt("2026-04-18T10:00:00Z"));
        m.departure_actual_runway = Some(dt("2026-04-18T10:05:00Z"));
        m.aircraft_icao24 = Some("3c6589".to_string());
        m.aircraft_icao = Some("a320".to_string());

        apply_aviationstack_metadata(&mut flight, m);

        assert_eq!(flight.route, Some(("FRA".to_string(), "MUC".to_string())));
        assert_eq!(
            flight.scheduled_departure_at,
            Some(dt("2026-04-18T09:45:00Z"))
        );
        assert_eq!(flight.takeoff_at, Some(dt("2026-04-18T10:05:00Z")));
        assert_eq!(flight.hex.as_deref(), Some("3C6589"));
        assert_eq!(flight.hex_source, Some(HexSource::AviationStack));
        assert_eq!(flight.aircraft_type.as_deref(), Some("A320"));
    }

    #[test]
    fn aviationstack_metadata_falls_back_to_actual_departure() {
        let mut flight = pending_flight();
        let mut m = metadata();
        m.departure_actual = Some(dt("2026-04-18T10:00:00Z"));

        apply_aviationstack_metadata(&mut flight, m);

        assert_eq!(flight.takeoff_at, Some(dt("2026-04-18T10:00:00Z")));
    }

    #[test]
    fn aviationstack_metadata_preserves_static_callsign_as_alias() {
        let mut flight = pending_flight();
        flight.identifier = FlightIdentifier::Callsign("AF1234".to_string());
        flight.callsign = Some("AFR1234".to_string());
        flight.alias_callsigns = vec!["AF1234".to_string(), "AFR1234".to_string()];
        let mut m = metadata();
        m.flight_iata = Some("AF1234".to_string());
        m.flight_icao = Some("KLM1234".to_string());

        apply_aviationstack_metadata(&mut flight, m);

        assert_eq!(flight.callsign.as_deref(), Some("KLM1234"));
        assert_eq!(
            flight.alias_callsigns,
            vec![
                "AF1234".to_string(),
                "AFR1234".to_string(),
                "KLM1234".to_string()
            ]
        );
    }

    #[test]
    fn detect_phase_holds_or_changes_on_level_and_step_down_samples() {
        const BERLIN: (f64, f64) = (52.37, 13.50);
        // (prior phase, position, destination, altitude ft, vertical rate fpm, expected)
        for (prior, pos, dest, alt, rate, expected) in [
            // A level-off during descent/approach is not a new cruise.
            (
                FlightPhase::Descent,
                None,
                None,
                34_000,
                0,
                FlightPhase::Descent,
            ),
            (
                FlightPhase::Approach,
                None,
                None,
                12_000,
                0,
                FlightPhase::Approach,
            ),
            (
                FlightPhase::Climb,
                None,
                None,
                34_000,
                0,
                FlightPhase::Cruise,
            ),
            // Cruise step-down: ~400 nm from Paris stays cruise, ~80 nm from
            // BER descends, unknown destination falls back to descent.
            (
                FlightPhase::Cruise,
                Some(BERLIN),
                Some((49.01, 2.55)),
                34_000,
                -800,
                FlightPhase::Cruise,
            ),
            (
                FlightPhase::Cruise,
                Some((51.50, 12.50)),
                Some(BERLIN),
                34_000,
                -800,
                FlightPhase::Descent,
            ),
            (
                FlightPhase::Cruise,
                Some(BERLIN),
                None,
                34_000,
                -800,
                FlightPhase::Descent,
            ),
        ] {
            let mut flight = tracked_flight_with(prior, CRUISE_STABLE_POLLS);
            (flight.lat, flight.lon) = (pos.map(|p| p.0), pos.map(|p| p.1));
            (flight.dest_lat, flight.dest_lon) = (dest.map(|d| d.0), dest.map(|d| d.1));
            assert_eq!(
                detect_phase(&flight, &aircraft_at(alt, rate)),
                expected,
                "{prior:?} {pos:?} -> {dest:?} at {alt} ft {rate} fpm"
            );
        }
    }

    #[test]
    fn parse_accepts_hex_and_callsigns() {
        for (input, expected) in [
            ("4ca87d", FlightIdentifier::Hex("4CA87D".to_string())),
            ("DLH1234", FlightIdentifier::Callsign("DLH1234".to_string())),
            (
                "RYR1234A",
                FlightIdentifier::Callsign("RYR1234A".to_string()),
            ),
            // All-hex-digit IATA flight numbers (DE1513 = Condor) must resolve as
            // flights, not raw ICAO24 addresses — the regression that motivated
            // the IATA-precedence rule.
            ("DE1513", FlightIdentifier::Callsign("DE1513".to_string())),
            ("AF1234", FlightIdentifier::Callsign("AF1234".to_string())),
            ("BA1234", FlightIdentifier::Callsign("BA1234".to_string())),
            ("AB1234", FlightIdentifier::Callsign("AB1234".to_string())),
            // Airline codes with a digit are flights too, but hex wins when both apply.
            ("U21234", FlightIdentifier::Callsign("U21234".to_string())),
            ("W61234", FlightIdentifier::Callsign("W61234".to_string())),
            ("3U8888", FlightIdentifier::Callsign("3U8888".to_string())),
            ("B6123", FlightIdentifier::Callsign("B6123".to_string())),
            ("B61234", FlightIdentifier::Hex("B61234".to_string())),
            ("A31234", FlightIdentifier::Hex("A31234".to_string())),
            ("N0123", FlightIdentifier::Callsign("N0123".to_string())),
        ] {
            assert_eq!(FlightIdentifier::parse(input).unwrap(), expected, "{input}");
        }
        for (input, is_flight_too) in [("A31234", true), ("4CA87D", false), ("DLH1234", false)] {
            assert_eq!(
                FlightIdentifier::parse(input).unwrap().flight_reading(),
                is_flight_too.then(|| FlightIdentifier::Callsign(input.to_string())),
                "{input}"
            );
        }
        assert!(FlightIdentifier::is_valid_icao24_hex("AB1234"));
    }

    #[test]
    fn parse_rejects_invalid_identifiers() {
        for input in ["../foo", "a/b", "ABCDEFGHI", "DLH1ä34", "", "   "] {
            assert!(FlightIdentifier::parse(input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn find_flight_index_prefers_own_names_over_the_transmitted_callsign() {
        let flight = |identifier: &str, callsign: &str, observed: Option<&str>| TrackedFlight {
            identifier: FlightIdentifier::parse(identifier).unwrap(),
            callsign: Some(callsign.to_string()),
            alias_callsigns: Vec::new(),
            observed_callsign: observed.map(str::to_string),
            ..pending_flight()
        };
        let codeshare = || TrackedFlight {
            alias_callsigns: vec!["AFR1234".to_string()],
            ..flight("AF1234", "KLM1234", None)
        };
        let seen_as_dlh9999 = || flight("DLH1929", "DLH1929", Some("DLH9999"));
        let with_hex = || TrackedFlight {
            hex: Some("4691C1".to_string()),
            ..flight("AEE1234", "AEE1234", None)
        };
        // LH123 is listed first and flies on the aircraft of DLH456.
        let swapped = || {
            vec![
                flight("LH123", "DLH123", Some("DLH456")),
                flight("DLH456", "DLH456", None),
            ]
        };
        for (flights, query, expected) in [
            (vec![codeshare()], "afr1234", Some(0)),
            (vec![flight("CFG1513", "CFG1513", None)], "DE1513", Some(0)),
            (vec![with_hex()], "4691c1", Some(0)),
            (vec![seen_as_dlh9999()], "dlh9999", Some(0)),
            (vec![seen_as_dlh9999()], "LH9999", Some(0)),
            (vec![seen_as_dlh9999()], "DLH8888", None),
            (swapped(), "DLH456", Some(1)),
            (swapped(), "LH456", Some(1)),
            // Tracked as an aircraft, it is not Aegean 1234.
            (
                vec![
                    flight("AEE1234", "AEE1234", None),
                    flight("A31234", "N76543", None),
                ],
                "A31234",
                Some(1),
            ),
        ] {
            assert_eq!(
                crate::aviation::tracker::commands::find_flight_index(&flights, query),
                expected,
                "{query}"
            );
        }
    }

    #[test]
    fn build_flight_view_reports_seen_age_and_falls_back_to_identifier() {
        let flight = TrackedFlight {
            identifier: FlightIdentifier::Callsign("RYR42".to_string()),
            callsign: None,
            hex: None,
            last_seen: Some(dt("2026-05-12T09:59:00Z")),
            ..pending_flight()
        };
        let state = FlightTrackerState {
            flights: vec![flight],
            flight_info_cache: Vec::new(),
            unsaved: false,
        };

        let views = build_flight_view(&state, dt("2026-05-12T10:00:00Z"));

        assert_eq!(views[0].identifier, "RYR42");
        assert_eq!(views[0].last_seen_secs_ago, Some(60));
    }

    #[test]
    fn build_flight_view_reports_what_an_arrival_ping_is_still_for() {
        for (arrival_announced, phase, expected) in [
            (false, FlightPhase::Cruise, ArrivalProgress::Ahead),
            // Before departure, not landed.
            (false, FlightPhase::Ground, ArrivalProgress::Ahead),
            (true, FlightPhase::Descent, ArrivalProgress::Announced),
            (true, FlightPhase::Ground, ArrivalProgress::Landed),
        ] {
            let state = FlightTrackerState {
                flights: vec![TrackedFlight {
                    phase,
                    arrival_announced,
                    ..pending_flight()
                }],
                ..FlightTrackerState::default()
            };
            let views = build_flight_view(&state, dt("2026-05-12T10:00:00Z"));
            assert_eq!(views[0].arrival, expected, "{arrival_announced} {phase}");
        }
    }

    /// Aurora's tool reads this JSON and is told the time is Berlin's.
    #[test]
    fn a_serialized_view_has_the_departure_in_berlin_time() {
        let view = TrackedFlightView {
            scheduled_departure: Some(dt("2026-05-12T10:00:00Z")),
            ..TrackedFlightView::default()
        };
        let json = serde_json::to_value(view).unwrap();
        assert_eq!(json["scheduled_departure"], "2026-05-12 12:00");
    }
}
