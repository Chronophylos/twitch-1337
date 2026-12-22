use tracing::warn;

use crate::aviation::{AviationstackFlightMetadata, NearbyAircraft, airport_coords};

use super::{FlightIdentifier, HexSource, TrackedFlight};

pub(crate) fn aircraft_callsign(ac: &NearbyAircraft) -> Option<&str> {
    ac.flight
        .as_deref()
        .map(str::trim)
        .filter(|callsign| !callsign.is_empty())
}

/// Store a route (ICAO or IATA codes) and the destination's coordinates.
pub(crate) fn set_route(flight: &mut TrackedFlight, origin: &str, dest: &str) {
    let origin = origin.trim().to_uppercase();
    let dest = dest.trim().to_uppercase();
    if origin.is_empty() || dest.is_empty() {
        return;
    }

    // An unlisted destination has no coordinates; the old ones would steer
    // descent and divert checks to the wrong airport.
    (flight.dest_lat, flight.dest_lon) =
        airport_coords(&dest).map_or((None, None), |(lat, lon, _)| (Some(lat), Some(lon)));
    flight.route = Some((origin, dest));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aviation::tracker::test_support;

    #[test]
    fn an_unlisted_destination_clears_the_old_coordinates() {
        let mut flight = test_support::tracked_flight();
        set_route(&mut flight, "EDDF", "EDDM");
        assert!(flight.dest_lat.is_some() && flight.dest_lon.is_some());
        set_route(&mut flight, "EDDF", "QQQQ");
        assert_eq!((flight.dest_lat, flight.dest_lon), (None, None));
    }

    #[test]
    fn an_earlier_flight_does_not_lend_its_times() {
        let mut flight = test_support::pending_flight();
        flight.takeoff_at = None;
        flight.scheduled_departure_at = None;
        let ago = |hours| Some(flight.tracked_at - jiff::SignedDuration::from_hours(hours));
        let metadata = AviationstackFlightMetadata {
            flight_status: Some("landed".into()),
            departure_scheduled: ago(24),
            departure_actual: ago(23),
            arrival_actual: ago(20),
            ..AviationstackFlightMetadata::default()
        };
        apply_aviationstack_metadata(&mut flight, metadata);
        assert_eq!(flight.takeoff_at, None);
        assert_eq!(flight.scheduled_departure_at, None);
    }
}

pub(crate) fn normalize_flight_code(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_uppercase())
    }
}

pub(crate) fn add_alias_callsign(flight: &mut TrackedFlight, value: &str) {
    let Some(alias) = normalize_flight_code(value) else {
        return;
    };
    if !flight
        .alias_callsigns
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&alias))
    {
        flight.alias_callsigns.push(alias);
    }
}

pub(crate) fn seed_flight_aliases(flight: &mut TrackedFlight) {
    if let FlightIdentifier::Callsign(callsign) = &flight.identifier {
        let callsign = callsign.clone();
        add_alias_callsign(flight, &callsign);
    }
    if let Some(callsign) = flight.callsign.clone() {
        add_alias_callsign(flight, &callsign);
    }
}

pub(crate) fn normalize_icao24(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() == 6 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(value.to_uppercase())
    } else {
        None
    }
}

pub(crate) fn set_hex_if_consistent(
    flight: &mut TrackedFlight,
    candidate: &str,
    source: HexSource,
    promote_aviationstack_to_adsb: bool,
) -> bool {
    let Some(hex) = normalize_icao24(candidate) else {
        return false;
    };

    if let Some(current) = flight.hex.as_deref()
        && !current.eq_ignore_ascii_case(&hex)
    {
        // Aviationstack's aircraft assignment is often stale (previous
        // rotation, swapped equipment). A target-confirmed ADS-B sighting on a
        // different airframe wins; any other disagreement keeps the current hex.
        let replace_aviationstack = source == HexSource::Adsb
            && promote_aviationstack_to_adsb
            && flight.hex_source == Some(HexSource::AviationStack);
        if !replace_aviationstack {
            return false;
        }
        warn!(
            identifier = %flight.identifier,
            aviationstack_hex = current,
            adsb_hex = %hex,
            "ADS-B confirmed a different airframe than Aviationstack assigned; replacing hex"
        );
        flight.hex = Some(hex);
        flight.hex_source = Some(HexSource::Adsb);
        return true;
    }

    flight.hex = Some(hex);
    match source {
        HexSource::UserInput => {
            if flight.hex_source.is_none() {
                flight.hex_source = Some(HexSource::UserInput);
            }
        }
        HexSource::AviationStack => {
            if flight.hex_source.is_none() {
                flight.hex_source = Some(HexSource::AviationStack);
            }
        }
        HexSource::Adsb => {
            if flight.hex_source.is_none()
                || (promote_aviationstack_to_adsb
                    && flight.hex_source == Some(HexSource::AviationStack))
            {
                flight.hex_source = Some(HexSource::Adsb);
            }
        }
    }

    true
}

/// The callsign expected on ADS-B. For a codeshare record that is the
/// operating flight's ICAO number, not the marketing one.
pub(crate) fn metadata_callsign(metadata: &AviationstackFlightMetadata) -> Option<String> {
    metadata
        .operating_flight_icao
        .as_deref()
        .and_then(normalize_flight_code)
        .or_else(|| {
            metadata
                .flight_icao
                .as_deref()
                .and_then(normalize_flight_code)
        })
        .or_else(|| {
            let airline = metadata.airline_icao.as_deref()?.trim();
            let number = metadata.flight_number.as_deref()?.trim();
            if airline.is_empty() || number.is_empty() {
                None
            } else {
                Some(format!("{}{}", airline.to_uppercase(), number))
            }
        })
}

pub(crate) fn apply_aviationstack_metadata(
    flight: &mut TrackedFlight,
    metadata: AviationstackFlightMetadata,
) {
    // Flight numbers repeat daily and a landed flight stays cached for a day.
    // A flight that arrived before this track began is an earlier one: its
    // route still helps, its times do not.
    let earlier_flight = metadata
        .arrival_actual
        .as_ref()
        .is_some_and(|arrival| *arrival <= flight.tracked_at);
    let takeoff_at = metadata.takeoff_time().filter(|_| !earlier_flight);

    if flight.scheduled_departure_at.is_none() && !earlier_flight {
        flight
            .scheduled_departure_at
            .clone_from(&metadata.departure_scheduled);
    }

    if let Some(iata) = metadata.flight_iata.as_deref() {
        add_alias_callsign(flight, iata);
    }
    if let Some(icao) = metadata.flight_icao.as_deref() {
        add_alias_callsign(flight, icao);
    }
    if let Some(iata) = metadata.operating_flight_iata.as_deref() {
        add_alias_callsign(flight, iata);
    }
    if let Some(callsign) = metadata_callsign(&metadata) {
        add_alias_callsign(flight, &callsign);
        flight.callsign = Some(callsign);
    }

    fn icao_or_iata<'a>(icao: Option<&'a str>, iata: Option<&'a str>) -> Option<&'a str> {
        icao.filter(|c| !c.trim().is_empty()).or(iata)
    }
    if let (Some(origin), Some(dest)) = (
        icao_or_iata(
            metadata.departure_icao.as_deref(),
            metadata.departure_iata.as_deref(),
        ),
        icao_or_iata(
            metadata.arrival_icao.as_deref(),
            metadata.arrival_iata.as_deref(),
        ),
    ) {
        set_route(flight, origin, dest);
    }

    if let Some(hex) = metadata.aircraft_icao24.as_deref() {
        set_hex_if_consistent(flight, hex, HexSource::AviationStack, false);
    }

    if flight.aircraft_type.is_none()
        && let Some(aircraft_type) = metadata.aircraft_icao
    {
        flight.aircraft_type = Some(aircraft_type.to_uppercase());
    }

    if let Some(takeoff_at) = takeoff_at {
        flight.takeoff_at = Some(takeoff_at);
    }
}
