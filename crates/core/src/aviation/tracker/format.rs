use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

use crate::aviation::AviationstackFlightMetadata;

use super::TrackedFlight;

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const FLIGHT_TIME_UNKNOWN: &str = "unbekannt (Takeoff nicht beobachtet)";
    pub const NO_FLIGHTS: &str = "Keine Fl\u{00fc}ge getrackt";

    pub fn track_started(prefix: impl Display, adsb_link: impl Display) -> String {
        format!("Tracke {prefix} Okayge{adsb_link}")
    }
    pub fn takeoff(prefix: impl Display) -> String {
        format!("{prefix} ist gestartet! \u{2708}")
    }
    pub fn cruise(prefix: impl Display, alt: impl Display) -> String {
        format!("{prefix} cruist auf {alt}")
    }
    pub fn descent(prefix: impl Display) -> String {
        format!("{prefix} hat Descent eingeleitet")
    }
    pub fn approach(prefix: impl Display) -> String {
        format!("{prefix} ist im Approach")
    }
    pub fn instead_of(dest: impl Display) -> String {
        format!(" statt in {dest}")
    }
    pub fn landed_elsewhere(
        prefix: impl Display,
        airport: impl Display,
        instead: impl Display,
        flight_time: impl Display,
    ) -> String {
        format!("\u{26a0} {prefix} ist in {airport}{instead} gelandet! Flugzeit: {flight_time}")
    }
    pub fn landed(prefix: impl Display, flight_time: impl Display) -> String {
        format!("{prefix} ist gelandet! Flugzeit: {flight_time}")
    }
    pub fn squawk_emergency(prefix: impl Display, code: &str, meaning: &str) -> String {
        format!("\u{26a0} {prefix} squawkt {code}! ({meaning})")
    }
    pub fn possible_divert(prefix: impl Display) -> String {
        format!("\u{26a0} {prefix} scheint zu diverten!")
    }
    pub fn tracking_lost(name: impl Display) -> String {
        format!("{name} Signal verloren, wird nicht mehr getrackt")
    }
    pub fn adsb_visible(prefix: impl Display) -> String {
        format!("{prefix} ist jetzt im ADS-B sichtbar")
    }
    pub fn pending_expired(prefix: impl Display) -> String {
        format!("{prefix} ist nicht im ADS-B aufgetaucht, wird nicht mehr getrackt")
    }
    pub fn observed_callsign(callsign: impl Display) -> String {
        format!(" | ADS-B aktuell {callsign}")
    }
    pub fn status_unconfirmed(
        prefix: impl Display,
        observed: impl Display,
        elapsed: impl Display,
        adsb_link: impl Display,
    ) -> String {
        format!(
            "{prefix} | Aircraft sichtbar, Zielflug noch nicht bestätigt{observed} | seit {elapsed} getrackt{adsb_link}"
        )
    }
    pub fn tracking_since(elapsed: impl Display) -> String {
        format!("seit {elapsed} getrackt")
    }
    pub fn flights_list(parts: impl Display) -> String {
        format!("Getrackte Fl\u{00fc}ge: {parts}")
    }
}

fn format_duration_hm(d: SignedDuration) -> String {
    let hours = d.as_hours();
    let mins = d.as_mins() % 60;
    if hours > 0 {
        format!("{hours}h{mins:02}m")
    } else {
        format!("{mins}m")
    }
}

fn format_alt(alt_ft: Option<i64>) -> String {
    match alt_ft {
        Some(ft) if ft >= 1000 => format!("FL{}", ft / 100),
        Some(ft) => format!("{ft}ft"),
        None => "?".to_string(),
    }
}

fn format_route(route: &Option<(String, String)>) -> String {
    match route {
        Some((orig, dest)) => format!(" {orig}\u{2192}{dest}"),
        None => String::new(),
    }
}

fn present(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn format_time(value: Option<Timestamp>, timezone: Option<&str>) -> Option<String> {
    let dt = value?;
    if let Some(tz_name) = present(timezone)
        && let Ok(tz) = TimeZone::get(tz_name)
    {
        return Some(dt.to_zoned_datetime(tz).strftime("%H:%M").to_string());
    }
    Some(dt.strftime("%H:%M").to_string())
}

fn first_present<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
}

fn format_airport(
    iata: Option<&str>,
    icao: Option<&str>,
    airport: Option<&str>,
    terminal: Option<&str>,
    gate: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    parts.push(
        first_present([iata, icao, airport])
            .map(str::trim)
            .unwrap_or("?")
            .to_string(),
    );
    if let Some(terminal) = present(terminal) {
        parts.push(format!("T{terminal}"));
    }
    if let Some(gate) = present(gate) {
        parts.push(format!("Gate {gate}"));
    }
    parts.join(" ")
}

fn delay_part(label: &str, delay: Option<i64>) -> Option<String> {
    let delay = delay?;
    if delay > 0 {
        Some(format!("{label} delay: {delay}m"))
    } else {
        None
    }
}

pub(crate) fn msg_aviationstack_info(
    metadata: &AviationstackFlightMetadata,
    now: Timestamp,
) -> String {
    let flight = first_present([
        metadata.flight_iata.as_deref(),
        metadata.flight_icao.as_deref(),
        metadata.flight_number.as_deref(),
    ])
    .unwrap_or("Flight");
    let airline = present(metadata.airline_name.as_deref())
        .map(|name| format!(" {name}"))
        .unwrap_or_default();
    let operated_by = first_present([
        metadata.operating_flight_iata.as_deref(),
        metadata.operating_flight_icao.as_deref(),
    ])
    .map(|op| format!(" (op. {})", op.to_uppercase()))
    .unwrap_or_default();
    let dep = format_airport(
        metadata.departure_iata.as_deref(),
        metadata.departure_icao.as_deref(),
        metadata.departure_airport.as_deref(),
        metadata.departure_terminal.as_deref(),
        metadata.departure_gate.as_deref(),
    );
    let arr = format_airport(
        metadata.arrival_iata.as_deref(),
        metadata.arrival_icao.as_deref(),
        metadata.arrival_airport.as_deref(),
        metadata.arrival_terminal.as_deref(),
        metadata.arrival_gate.as_deref(),
    );

    let mut parts = vec![
        format!("{flight}{airline}{operated_by}"),
        format!("{dep} -> {arr}"),
    ];

    if let Some(dep_time) = format_time(
        metadata
            .departure_actual_runway
            .or(metadata.departure_actual)
            .or(metadata.departure_estimated)
            .or(metadata.departure_scheduled),
        metadata.departure_timezone.as_deref(),
    ) {
        parts.push(format!("Dep: {dep_time}"));
    }
    if let Some(arr_time) = format_time(
        metadata
            .arrival_actual
            .or(metadata.arrival_estimated)
            .or(metadata.arrival_scheduled),
        metadata.arrival_timezone.as_deref(),
    ) {
        parts.push(format!("Arr: {arr_time}"));
    }
    if let Some(baggage) = present(metadata.arrival_baggage.as_deref()) {
        parts.push(format!("Baggage: {baggage}"));
    }
    if let Some(part) = delay_part("Dep", metadata.departure_delay_minutes) {
        parts.push(part);
    }
    if let Some(part) = delay_part("Arr", metadata.arrival_delay_minutes) {
        parts.push(part);
    }
    if let Some(status) = present(metadata.effective_flight_status(now)) {
        parts.push(format!("Status: {status}"));
    }

    let mut aircraft = Vec::new();
    if let Some(aircraft_type) = present(metadata.aircraft_icao.as_deref()) {
        aircraft.push(aircraft_type.to_string());
    }
    if let Some(registration) = present(metadata.aircraft_registration.as_deref()) {
        aircraft.push(registration.to_string());
    }
    if !aircraft.is_empty() {
        parts.push(format!("Aircraft: {}", aircraft.join(" ")));
    }
    if let Some(icao24) = present(metadata.aircraft_icao24.as_deref()) {
        parts.push(format!("ICAO24: {}", icao24.to_uppercase()));
    }

    parts.join(" | ")
}

fn format_adsb_link_suffix(hex: Option<&str>) -> String {
    present(hex)
        .map(|hex| {
            format!(
                " | https://globe.adsbexchange.com/?icao={}",
                hex.to_ascii_lowercase()
            )
        })
        .unwrap_or_default()
}

fn format_flight_prefix(flight: &TrackedFlight) -> String {
    let name = flight
        .callsign
        .as_deref()
        .unwrap_or(flight.identifier.as_str());
    let typ = flight
        .aircraft_type
        .as_ref()
        .map(|t| format!(" ({t})"))
        .unwrap_or_default();
    let route = format_route(&flight.route);
    format!("{name}{typ}{route}")
}

pub(crate) fn msg_track_started(flight: &TrackedFlight) -> String {
    msg::track_started(
        format_flight_prefix(flight),
        format_adsb_link_suffix(flight.hex.as_deref()),
    )
}

pub(crate) fn msg_takeoff(flight: &TrackedFlight) -> String {
    msg::takeoff(format_flight_prefix(flight))
}

pub(crate) fn msg_cruise(flight: &TrackedFlight) -> String {
    msg::cruise(format_flight_prefix(flight), format_alt(flight.altitude_ft))
}

pub(crate) fn msg_descent(flight: &TrackedFlight) -> String {
    msg::descent(format_flight_prefix(flight))
}

pub(crate) fn msg_approach(flight: &TrackedFlight) -> String {
    msg::approach(format_flight_prefix(flight))
}

pub(crate) fn msg_landing(
    flight: &TrackedFlight,
    takeoff_at: Option<Timestamp>,
    elsewhere: Option<&str>,
    now: Timestamp,
) -> String {
    let flight_time = match takeoff_at {
        Some(takeoff_at) => format_duration_hm(now.duration_since(takeoff_at)),
        None => msg::FLIGHT_TIME_UNKNOWN.to_string(),
    };
    let prefix = format_flight_prefix(flight);
    match elsewhere {
        Some(airport) => {
            let instead = flight
                .route
                .as_ref()
                .map(|(_, dest)| msg::instead_of(dest))
                .unwrap_or_default();
            msg::landed_elsewhere(prefix, airport, instead, flight_time)
        }
        None => msg::landed(prefix, flight_time),
    }
}

pub(crate) fn msg_squawk_emergency(flight: &TrackedFlight, code: &str, meaning: &str) -> String {
    msg::squawk_emergency(format_flight_prefix(flight), code, meaning)
}

pub(crate) fn msg_possible_divert(flight: &TrackedFlight) -> String {
    msg::possible_divert(format_flight_prefix(flight))
}

pub(crate) fn msg_tracking_lost(flight: &TrackedFlight) -> String {
    let name = flight
        .callsign
        .as_deref()
        .unwrap_or(flight.identifier.as_str());
    msg::tracking_lost(name)
}

pub(crate) fn msg_adsb_visible(flight: &TrackedFlight) -> String {
    msg::adsb_visible(format_flight_prefix(flight))
}

pub(crate) fn msg_pending_expired(flight: &TrackedFlight) -> String {
    msg::pending_expired(format_flight_prefix(flight))
}

pub(crate) fn msg_flight_status(flight: &TrackedFlight, now: Timestamp) -> String {
    let adsb_link = format_adsb_link_suffix(flight.hex.as_deref());
    let prefix = format_flight_prefix(flight);
    if flight.target_confirmation == super::TargetConfirmation::AircraftVisible {
        let observed = flight
            .observed_callsign
            .as_deref()
            .map(msg::observed_callsign)
            .unwrap_or_default();
        let elapsed = now.duration_since(flight.tracked_at);
        return msg::status_unconfirmed(prefix, observed, format_duration_hm(elapsed), adsb_link);
    }

    let alt = format_alt(flight.altitude_ft);
    let speed = flight
        .ground_speed_kts
        .map(|gs| format!(" | {gs:.0}kts"))
        .unwrap_or_default();
    let squawk = flight
        .squawk
        .as_ref()
        .map(|s| format!(" | Squawk {s}"))
        .unwrap_or_default();
    let elapsed = now.duration_since(flight.tracked_at);
    let tracking_time = msg::tracking_since(format_duration_hm(elapsed));
    format!(
        "{prefix} | {} {alt}{speed}{squawk} | {tracking_time}{adsb_link}",
        flight.phase
    )
}

pub(crate) fn msg_flights_list(flights: &[TrackedFlight]) -> String {
    if flights.is_empty() {
        return msg::NO_FLIGHTS.to_string();
    }
    let parts: Vec<String> = flights
        .iter()
        .map(|f| {
            let name = f.callsign.as_deref().unwrap_or(f.identifier.as_str());
            let alt = format_alt(f.altitude_ft);
            let phase = if f.target_confirmation == super::TargetConfirmation::AircraftVisible {
                "AircraftVisible".to_string()
            } else {
                format!("{}", f.phase)
            };
            format!("{name} ({phase} {alt})")
        })
        .collect();
    let mut msg = msg::flights_list(parts.join(" | "));
    if flights.len() == 1 {
        msg.push_str(&format_adsb_link_suffix(flights[0].hex.as_deref()));
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aviation::tracker::{
        TargetConfirmation,
        test_support::{dt, tracked_flight},
    };

    /// A confirmed, non-visible flight with `hex` swapped in, off the shared
    /// fixture so this module doesn't carry its own full-field copy.
    fn status_flight(hex: Option<&str>) -> TrackedFlight {
        TrackedFlight {
            hex: hex.map(str::to_string),
            target_confirmation: TargetConfirmation::ConfirmedByCallsign,
            ..tracked_flight()
        }
    }

    #[test]
    fn msg_aviationstack_info_uses_local_times_and_infers_active() {
        use crate::aviation::types::AviationstackFlightMetadata;

        let metadata = AviationstackFlightMetadata {
            flight_iata: Some("TK751".into()),
            airline_name: Some("Turkish Airlines".into()),
            flight_status: Some("scheduled".into()),
            departure_iata: Some("ISB".into()),
            departure_gate: Some("B6".into()),
            departure_timezone: Some("Asia/Karachi".into()),
            departure_scheduled: Some("2026-07-19T04:15:00Z".parse().unwrap()),
            arrival_iata: Some("IST".into()),
            arrival_terminal: Some("I".into()),
            arrival_timezone: Some("Europe/Istanbul".into()),
            arrival_scheduled: Some("2026-07-19T10:30:00Z".parse().unwrap()),
            ..AviationstackFlightMetadata::default()
        };
        let now: Timestamp = "2026-07-19T07:13:00Z".parse().unwrap();

        let msg = msg_aviationstack_info(&metadata, now);

        assert_eq!(
            msg,
            "TK751 Turkish Airlines | ISB Gate B6 -> IST TI | Dep: 09:15 | Arr: 13:30 | Status: active"
        );
    }

    #[test]
    fn adsb_link_is_appended_only_when_hex_known() {
        type Render = fn(&TrackedFlight) -> String;
        let renderers: [(&str, Render); 3] = [
            ("track_started", msg_track_started),
            ("flight_status", |f| {
                msg_flight_status(f, dt("2026-04-18T12:30:00Z"))
            }),
            ("single-flight list", |f| {
                msg_flights_list(std::slice::from_ref(f))
            }),
        ];
        for (name, render) in renderers {
            let without = render(&status_flight(None));
            assert!(!without.contains("adsbexchange"), "{name}: {without}");
            assert_eq!(
                render(&status_flight(Some("3C6589"))),
                format!("{without} | https://globe.adsbexchange.com/?icao=3c6589"),
                "{name}"
            );
        }
    }

    #[test]
    fn msg_flights_list_omits_adsb_links_for_multiple_flights() {
        let second = TrackedFlight {
            callsign: Some("BAW123".to_string()),
            hex: Some("400123".to_string()),
            target_confirmation: TargetConfirmation::ConfirmedByCallsign,
            ..tracked_flight()
        };

        let msg = msg_flights_list(&[status_flight(Some("3C6589")), second]);

        assert_eq!(
            msg,
            "Getrackte Fl\u{00fc}ge: DLH1929 (Cruise FL120) | BAW123 (Cruise FL120)"
        );
    }
}
