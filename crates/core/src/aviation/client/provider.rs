use async_trait::async_trait;
use eyre::Result;
use jiff::civil::Date;

use crate::aviation::tracker::FlightIdentifier;
use crate::aviation::types::{AviationstackFlightMetadata, FlightRoute, NearbyAircraft};

use super::AviationClient;

/// ADS-B position, route and schedule lookups used by the flight-tracker poll loop.
#[async_trait]
pub trait AdsbProvider: Send + Sync {
    async fn get_aircraft_by_hex(&self, hex: &str) -> Result<Option<NearbyAircraft>>;
    async fn get_aircraft_by_callsign(
        &self,
        callsign: &str,
        preferred_hex: Option<&str>,
    ) -> Result<Option<NearbyAircraft>>;
    async fn get_flight_route(&self, callsign: &str) -> Result<Option<FlightRoute>>;
    async fn resolve_callsign(&self, input: &str) -> String;
    fn aviationstack_enabled(&self) -> bool;
    /// The flight's record for its departure `date`.
    async fn get_flight_on(
        &self,
        _identifier: &FlightIdentifier,
        _callsign: Option<&str>,
        _date: Date,
    ) -> Result<Option<AviationstackFlightMetadata>> {
        Ok(None)
    }
}

#[async_trait]
impl AdsbProvider for AviationClient {
    async fn get_aircraft_by_hex(&self, hex: &str) -> Result<Option<NearbyAircraft>> {
        self.get_aircraft_by_hex(hex).await
    }

    async fn get_aircraft_by_callsign(
        &self,
        callsign: &str,
        preferred_hex: Option<&str>,
    ) -> Result<Option<NearbyAircraft>> {
        self.get_aircraft_by_callsign(callsign, preferred_hex).await
    }

    async fn get_flight_route(&self, callsign: &str) -> Result<Option<FlightRoute>> {
        self.get_flight_route(callsign).await
    }

    async fn resolve_callsign(&self, input: &str) -> String {
        self.resolve_callsign(input).await
    }

    fn aviationstack_enabled(&self) -> bool {
        self.aviationstack_enabled()
    }

    async fn get_flight_on(
        &self,
        identifier: &FlightIdentifier,
        callsign: Option<&str>,
        date: Date,
    ) -> Result<Option<AviationstackFlightMetadata>> {
        self.get_aviationstack_flight_metadata(identifier, callsign, Some(date))
            .await
    }
}
