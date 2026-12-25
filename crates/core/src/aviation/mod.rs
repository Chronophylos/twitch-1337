//! Aviation features: ADS-B + flight metadata clients, airport and airline
//! tables, flight tracking, and the flight commands.
//!
//! Submodules:
//! - `client`: HTTP clients (ADS-B aggregators, adsbdb, Aviationstack).
//! - `commands`: command handlers (`random_flight`, `track`, etc).
//! - `location`: embedded data tables + IATA/ICAO predicates.
//! - `tracker`: long-running flight tracker task.
//! - `types`: API response types.
//!
//! If the aviation client fails to build at startup, the bot logs it and
//! runs without the flight tracker and the track commands; it never aborts.

mod client;
pub mod commands;
mod location;
pub mod tracker;
mod types;
pub mod volanta;

pub use client::{AdsbProvider, AviationClient};
pub use tracker::{FlightIdentifier, TrackerCommand, run_flight_tracker};
pub use types::{Airport, AltBaro, AviationstackFlightMetadata, FlightRoute, NearbyAircraft};

pub(crate) use location::{airport_coords, nearest_airport};

pub(crate) fn is_iata_flight_number(s: &str) -> bool {
    location::is_iata_flight_number(s)
}

pub(crate) fn is_icao_flight_number(s: &str) -> bool {
    location::is_icao_flight_number(s)
}
