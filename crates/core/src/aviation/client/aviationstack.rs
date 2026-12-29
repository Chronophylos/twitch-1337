//! Aviationstack flight-metadata enrichment: the per-query HTTP call, the
//! ordered IATA→ICAO query plan, and the runtime config carrying the key.

use std::time::Duration;

use eyre::{Result, WrapErr as _};
use jiff::civil::Date;
use secrecy::{ExposeSecret as _, SecretString};
use tracing::{debug, warn};

use crate::aviation::location::{is_iata_flight_number, is_icao_flight_number};
use crate::aviation::tracker::FlightIdentifier;
use crate::aviation::types::{AviationstackFlightMetadata, AviationstackFlightsResponse};
use twitch_1337_outbound::SendTraced as _;

use super::AviationClient;

/// Aviation-crate-internal runtime config for the Aviationstack HTTP enrichment
/// endpoint. `api_key` comes from config.toml bootstrap; `base_url` and
/// `timeout_secs` come from the dashboard settings store.
#[derive(Clone)]
pub(crate) struct AviationstackConfig {
    pub(crate) api_key: SecretString,
    pub(crate) base_url: String,
    pub(crate) timeout_secs: u64,
}

impl AviationClient {
    /// The flight's record; with `date`, only the one departing on that date
    /// (local to the departure airport). The date is matched here because the
    /// `flight_date` parameter needs a paid plan.
    pub async fn get_aviationstack_flight_metadata(
        &self,
        identifier: &FlightIdentifier,
        callsign: Option<&str>,
        date: Option<Date>,
    ) -> Result<Option<AviationstackFlightMetadata>> {
        let Some(config) = &self.aviationstack else {
            return Ok(None);
        };
        let queries = aviationstack_queries(identifier, callsign);
        if queries.is_empty() {
            debug!(identifier = %identifier, "Skipping aviationstack lookup: no callsign query");
            return Ok(None);
        }

        // Tried in order: a marketing IATA number (e.g. DE1513) may be missing
        // from aviationstack even when the resolved operating ICAO callsign
        // (CFG1513) is indexed, so `aviationstack_queries` appends the ICAO form.
        // A transient error on a non-final query must not block the fallback;
        // only the last query's error propagates.
        let last = queries.len() - 1;
        for (i, (query_key, query_value)) in queries.iter().enumerate() {
            match self
                .aviationstack_query_one(config, query_key, query_value, date)
                .await
            {
                Ok(Some(metadata)) => return Ok(Some(metadata)),
                Ok(None) => {}
                Err(_) if i < last => {
                    warn!(
                        query_key,
                        "aviationstack query failed; trying fallback query"
                    );
                }
                Err(e) => return Err(e),
            }
        }

        Ok(None)
    }

    async fn aviationstack_query_one(
        &self,
        config: &AviationstackConfig,
        query_key: &str,
        query_value: &str,
        date: Option<Date>,
    ) -> Result<Option<AviationstackFlightMetadata>> {
        let url = format!("{}/flights", config.base_url.trim_end_matches('/'));
        debug!(
            query_key,
            query_value = %query_value,
            "Fetching flight metadata from aviationstack"
        );

        let timeout = Duration::from_secs(config.timeout_secs);
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("access_key", config.api_key.expose_secret()),
                (query_key, query_value),
                // The records of one flight number: its last few days.
                ("limit", if date.is_some() { "100" } else { "1" }),
            ])
            .timeout(timeout)
            .send_traced()
            .await
            // The URL carries `access_key`; a reqwest error keeps it and the
            // caller logs the chain.
            .map_err(reqwest::Error::without_url)
            .wrap_err("Failed to send request to aviationstack")?;

        let status = resp.status();
        if status.is_client_error() {
            let code = status.as_u16();
            if aviationstack_4xx_is_actionable(code) {
                warn!(
                    provider = "aviationstack",
                    endpoint_kind = "flight_metadata",
                    status = code,
                    query_key,
                    "aviationstack refused request (auth/quota); enrichment degraded"
                );
            } else {
                debug!(
                    provider = "aviationstack",
                    endpoint_kind = "flight_metadata",
                    status = code,
                    query_key,
                    "aviationstack returned client response"
                );
            }
            return Ok(None);
        }
        if !status.is_success() {
            return Err(eyre::eyre!("aviationstack returned {status}"));
        }

        let resp: AviationstackFlightsResponse = resp
            .json()
            .await
            .map_err(twitch_1337_outbound::JsonError::without_url)
            .wrap_err("Failed to parse aviationstack response")?;

        Ok(resp
            .data
            .into_iter()
            .map(AviationstackFlightMetadata::from)
            .find(|metadata| date.is_none_or(|date| metadata.departs_on(date))))
    }
}

/// Whether an aviationstack 4xx is operationally actionable (bad key, plan
/// limit, quota) and so warrants a `warn` rather than a quiet `debug`. Other
/// 4xx (e.g. 404 no-match) are routine and stay quiet.
fn aviationstack_4xx_is_actionable(status: u16) -> bool {
    matches!(status, 401 | 403 | 429)
}

/// Ordered aviationstack `/flights` queries to try for an identifier.
///
/// A marketing IATA number (e.g. DE1513) may be missing from aviationstack even
/// when the resolved operating ICAO callsign (CFG1513) is indexed, so an IATA
/// query is followed by the resolved ICAO as a fallback. Empty when there is
/// nothing to query.
fn aviationstack_queries(
    identifier: &FlightIdentifier,
    callsign: Option<&str>,
) -> Vec<(&'static str, String)> {
    let candidate = match identifier {
        FlightIdentifier::Callsign(value) => value.as_str(),
        FlightIdentifier::Hex(_) => match callsign {
            Some(callsign) => callsign,
            None => return Vec::new(),
        },
    }
    .trim();

    if candidate.is_empty() {
        return Vec::new();
    }

    let candidate = candidate.to_uppercase();
    if is_iata_flight_number(&candidate) {
        let mut queries = vec![("flight_iata", candidate.clone())];
        if let Some(icao) = callsign.map(str::trim).filter(|c| !c.is_empty()) {
            let icao = icao.to_uppercase();
            if is_icao_flight_number(&icao) && icao != candidate {
                queries.push(("flight_icao", icao));
            }
        }
        queries
    } else if is_icao_flight_number(&candidate)
        || !matches!(identifier, FlightIdentifier::Hex(_))
        || callsign.is_some()
    {
        vec![("flight_icao", candidate)]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn aviation_client() -> AviationClient {
        crate::install_crypto_provider();
        AviationClient::new().unwrap()
    }

    #[test]
    fn aviationstack_queries_plan() {
        let callsign = |s: &str| FlightIdentifier::Callsign(s.to_string());
        let q = |pairs: &[(&'static str, &str)]| -> Vec<(&'static str, String)> {
            pairs.iter().map(|&(k, v)| (k, v.to_string())).collect()
        };
        assert_eq!(
            aviationstack_queries(&callsign("LH1929"), None),
            q(&[("flight_iata", "LH1929")])
        );
        assert_eq!(
            aviationstack_queries(&callsign("DLH1929"), None),
            q(&[("flight_icao", "DLH1929")])
        );
        // IATA marketing number falls back to the resolved operating ICAO.
        assert_eq!(
            aviationstack_queries(&callsign("DE1513"), Some("CFG1513")),
            q(&[("flight_iata", "DE1513"), ("flight_icao", "CFG1513")])
        );
        assert_eq!(
            aviationstack_queries(&callsign("A31234"), Some("AEE1234")),
            q(&[("flight_iata", "A31234"), ("flight_icao", "AEE1234")])
        );
        // A resolved callsign that is not an ICAO flight number adds no fallback.
        assert_eq!(
            aviationstack_queries(&callsign("LH1929"), Some("4CA87D")),
            q(&[("flight_iata", "LH1929")])
        );
    }

    #[tokio::test]
    async fn aviationstack_4xx_is_quiet_miss_without_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/flights"))
            .respond_with(ResponseTemplate::new(404).set_body_string("no matching flights"))
            .mount(&server)
            .await;

        let client = aviation_client().with_aviationstack(
            Some(SecretString::new("test-key".into())),
            server.uri(),
            5,
        );

        let metadata = client
            .get_aviationstack_flight_metadata(
                &FlightIdentifier::Callsign("DLH1234".to_string()),
                Some("DLH1234"),
                None,
            )
            .await
            .expect("4xx is a sanitized provider outcome");
        assert!(metadata.is_none());
    }

    const SECRET_KEY: &str = "avs-secret-key-0123";

    async fn failed_lookup_error(response: ResponseTemplate) -> String {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/flights"))
            .respond_with(response)
            .mount(&server)
            .await;
        let client = aviation_client().with_aviationstack(
            Some(SecretString::new(SECRET_KEY.into())),
            server.uri(),
            1,
        );
        let error = client
            .get_aviationstack_flight_metadata(
                &FlightIdentifier::Callsign("DLH1234".to_string()),
                Some("DLH1234"),
                None,
            )
            .await
            .expect_err("lookup must fail");
        // `?error` is how the tracker logs it: the full chain, Debug form.
        format!("{error:?}")
    }

    #[tokio::test]
    async fn undecodable_response_error_omits_api_key() {
        let logged =
            failed_lookup_error(ResponseTemplate::new(200).set_body_string("<html>oops")).await;
        assert!(!logged.contains(SECRET_KEY), "{logged}");
    }

    #[tokio::test]
    async fn timed_out_request_error_omits_api_key() {
        let logged =
            failed_lookup_error(ResponseTemplate::new(200).set_delay(Duration::from_secs(3))).await;
        assert!(logged.contains("Failed to send request"), "{logged}");
        assert!(!logged.contains(SECRET_KEY), "{logged}");
    }
}
