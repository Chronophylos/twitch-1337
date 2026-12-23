//! Embedded location data + IATA/ICAO predicates + location resolution.
//!
//! PLZ and airport tables come from packed blobs in `twitch_1337_data::location`
//! and are indexed into `OnceLock` `HashMap`s. Airlines stay as `include_str!`
//! CSV. Predicate helpers (`is_iata_flight_number` etc.) are used by both
//! `client/` (for `resolve_callsign` / `aviationstack_queries`) and
//! `resolve_location`.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use eyre::Result;
use tracing::{trace, warn};

use twitch_1337_data::location::{LookupAirport, lookup_airports, plz_entries};
use twitch_1337_data::raw::AIRLINES_CSV;

use super::{AviationClient, FlightIdentifier};

const UP_NOMINATIM_TIMEOUT: Duration = Duration::from_secs(5);

// --- PLZ Lookup ---

fn plz_table() -> &'static HashMap<&'static str, (f64, f64)> {
    static TABLE: OnceLock<HashMap<&'static str, (f64, f64)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        trace!("Initializing PLZ lookup table from baked data");
        plz_entries()
            .map(|e| (e.plz, (f64::from(e.lat), f64::from(e.lon))))
            .collect()
    })
}

fn plz_to_coords(plz: &str) -> Option<(f64, f64)> {
    plz_table().get(plz).copied()
}

fn is_valid_plz(plz: &str) -> bool {
    plz.len() == 5 && plz.chars().all(|c| c.is_ascii_digit())
}

// --- Airport Lookup ---

struct AirportData {
    by_icao: HashMap<&'static str, LookupAirport>,
    by_iata: HashMap<&'static str, LookupAirport>,
}

fn airport_data() -> &'static AirportData {
    static DATA: OnceLock<AirportData> = OnceLock::new();
    DATA.get_or_init(|| {
        trace!("Initializing airport lookup tables from baked data");
        let mut by_icao = HashMap::new();
        let mut by_iata = HashMap::new();
        for apt in lookup_airports() {
            if let Some(icao) = apt.icao {
                by_icao.insert(icao, apt);
            }
            if let Some(iata) = apt.iata {
                by_iata.insert(iata, apt);
            }
        }
        AirportData { by_icao, by_iata }
    })
}

fn icao_to_coords(code: &str) -> Option<(f64, f64, &'static str)> {
    airport_data()
        .by_icao
        .get(code)
        .map(|a| (f64::from(a.lat), f64::from(a.lon), a.name))
}

fn iata_to_coords(code: &str) -> Option<(f64, f64, &'static str)> {
    airport_data()
        .by_iata
        .get(code)
        .map(|a| (f64::from(a.lat), f64::from(a.lon), a.name))
}

/// Coordinates for an ICAO or IATA airport code (ICAO tried first).
pub(crate) fn airport_coords(code: &str) -> Option<(f64, f64, &'static str)> {
    icao_to_coords(code).or_else(|| iata_to_coords(code))
}

/// IATA-coded airports this close to a point win over a nearer uncoded strip
/// or heliport; scheduled traffic lands at IATA-coded fields.
const NEAREST_IATA_PREFERENCE_NM: f64 = 10.0;

pub(crate) struct NearestAirport {
    /// ICAO code when present, IATA otherwise.
    pub code: &'static str,
    pub name: &'static str,
}

/// Nearest baked airport to a point. Linear scan — called once per landing.
pub(crate) fn nearest_airport(lat: f64, lon: f64) -> Option<NearestAirport> {
    let mut nearest: Option<(f64, LookupAirport)> = None;
    let mut nearest_iata: Option<(f64, LookupAirport)> = None;
    for apt in lookup_airports() {
        let d = random_flight::geo::haversine_distance_nm(
            lat,
            lon,
            f64::from(apt.lat),
            f64::from(apt.lon),
        );
        if nearest.is_none_or(|(best, _)| d < best) {
            nearest = Some((d, apt));
        }
        if apt.iata.is_some() && nearest_iata.is_none_or(|(best, _)| d < best) {
            nearest_iata = Some((d, apt));
        }
    }
    let (_, apt) = nearest_iata
        .filter(|(d, _)| *d <= NEAREST_IATA_PREFERENCE_NM)
        .or(nearest)?;
    Some(NearestAirport {
        code: apt.icao.or(apt.iata)?,
        name: apt.name,
    })
}

// --- Airline IATA-to-ICAO Lookup ---

const AIRLINE_DATA: &str = AIRLINES_CSV;

/// Returns the static IATA→ICAO airline code table (lazy-initialized).
pub(super) fn airline_table() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| {
        trace!("Initializing airline IATA→ICAO lookup table from CSV data");
        let mut map = HashMap::new();
        for line in AIRLINE_DATA.lines() {
            let Some((iata, icao)) = line.split_once(',') else {
                continue;
            };
            let iata = iata.trim();
            let icao = icao.trim();
            if iata.len() == 2 && icao.len() == 3 {
                map.insert(iata, icao);
            }
        }
        map
    })
}

/// Check if input looks like an IATA flight number: a 2-character airline code
/// plus 1-4 digits. Any two letters count as a code; a code with a digit (`U2`,
/// `3U`) counts only when it is in [`airline_table`].
///
/// Two ambiguous digit-code shapes are not flight numbers: a string that is
/// also a valid ICAO24 hex (`B61234`), and `N` + digit (`N4123`), which may be
/// a US registration.
pub(super) fn is_iata_flight_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 3 || bytes.len() > 6 || !bytes[2..].iter().all(u8::is_ascii_digit) {
        return false;
    }
    match (bytes[0], bytes[1]) {
        (b'A'..=b'Z', b'A'..=b'Z') => true,
        (b'N', b'0'..=b'9') => false,
        (b'A'..=b'Z', b'0'..=b'9') | (b'0'..=b'9', b'A'..=b'Z') => {
            airline_table().contains_key(&s[..2]) && !FlightIdentifier::is_valid_icao24_hex(s)
        }
        _ => false,
    }
}

pub(super) fn is_icao_flight_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 4 || bytes.len() > 7 {
        return false;
    }
    bytes[..3].iter().all(u8::is_ascii_uppercase)
        && bytes[..3].iter().all(u8::is_ascii_alphabetic)
        && bytes[3..].iter().all(u8::is_ascii_digit)
}

fn is_icao_pattern(s: &str) -> bool {
    s.len() == 4 && s.chars().all(|c| c.is_ascii_alphabetic())
}

fn is_iata_pattern(s: &str) -> bool {
    s.len() == 3 && s.chars().all(|c| c.is_ascii_alphabetic())
}

// --- Location Resolution ---

pub(super) struct ResolvedLocation {
    pub lat: f64,
    pub lon: f64,
    pub display_name: String,
}

pub(super) enum ResolveResult {
    Found(ResolvedLocation),
    PlzNotFound,
    NotFound,
}

pub(super) async fn resolve_location(
    input: &str,
    aviation_client: &AviationClient,
) -> Result<ResolveResult> {
    // 1. PLZ: 5 ASCII digits — no fallthrough on miss
    if is_valid_plz(input) {
        return match plz_to_coords(input) {
            Some((lat, lon)) => Ok(ResolveResult::Found(ResolvedLocation {
                lat,
                lon,
                display_name: input.to_string(),
            })),
            None => Ok(ResolveResult::PlzNotFound),
        };
    }

    // Uppercase once for airport code lookups (keys stored uppercase)
    let upper = input.to_uppercase();

    // 2. ICAO: 4 ASCII letters — falls through to Nominatim on miss
    if is_icao_pattern(input)
        && let Some((lat, lon, name)) = icao_to_coords(&upper)
    {
        return Ok(ResolveResult::Found(ResolvedLocation {
            lat,
            lon,
            display_name: name.to_string(),
        }));
    }

    // 3. IATA: 3 ASCII letters — falls through to Nominatim on miss
    if is_iata_pattern(input)
        && let Some((lat, lon, name)) = iata_to_coords(&upper)
    {
        return Ok(ResolveResult::Found(ResolvedLocation {
            lat,
            lon,
            display_name: name.to_string(),
        }));
    }

    // 4. Nominatim: universal fallback
    let result = tokio::time::timeout(
        UP_NOMINATIM_TIMEOUT,
        aviation_client.geocode_nominatim(input),
    )
    .await;

    match result {
        Ok(Ok(Some(location))) => Ok(ResolveResult::Found(location)),
        Ok(Ok(None)) => Ok(ResolveResult::NotFound),
        Ok(Err(e)) => Err(e.wrap_err("Nominatim geocoding failed")),
        Err(_) => {
            warn!(input = %input, "Nominatim request timed out");
            Err(eyre::eyre!("Nominatim request timed out"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_number_patterns() {
        for s in ["TP247", "LH5765", "BA12", "AA1", "EI1234", "B6123"] {
            assert!(is_iata_flight_number(s), "{s}");
        }
        for s in ["TAP247", "DLH5765", "", "TP", "12345", "ABCDEF", "TP12345"] {
            assert!(!is_iata_flight_number(s), "{s}");
        }
        // Q1 is no airline code, B61234 is also hex, N4123 may be a registration.
        for s in ["Q1234", "B61234", "N4123"] {
            assert!(!is_iata_flight_number(s), "{s}");
        }
        for s in ["DLH1", "TAP247", "DLH5765", "BAW1234"] {
            assert!(is_icao_flight_number(s), "{s}");
        }
        for s in ["", "DL", "DLH", "LH5765", "dlh123", "DLH12345", "4CA87D"] {
            assert!(!is_icao_flight_number(s), "{s}");
        }
    }

    #[test]
    fn nearest_airport_prefers_close_iata_field_else_plain_nearest() {
        // Egelsbach (EDFE, no IATA) is within 10 nm of Frankfurt.
        assert_eq!(nearest_airport(49.9608, 8.6436).unwrap().code, "EDDF");
        // Bautzen (EDAB, no IATA) has no IATA field within 10 nm.
        assert_eq!(nearest_airport(51.19361, 14.519722).unwrap().code, "EDAB");
    }

    #[test]
    fn airport_coords_accepts_icao_and_legacy_iata() {
        for code in ["EDDF", "FRA"] {
            let (_, _, name) = airport_coords(code).expect(code);
            assert!(name.to_ascii_lowercase().contains("frankfurt"), "{code}");
        }
    }

    #[test]
    fn eddf_resolves_via_baked_table() {
        let (lat, lon, name) = icao_to_coords("EDDF").expect("EDDF");
        assert!(name.to_ascii_lowercase().contains("frankfurt"));
        assert!((lat - 50.03).abs() < 0.1);
        assert!((lon - 8.57).abs() < 0.1);
    }
}
