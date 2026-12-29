//! Position aggregation: the readsb-v2 aggregator set, the per-backend
//! health/parking state machine, the merge of per-backend aircraft lists into a
//! coverage superset, and the `get_aircraft_by_*` entry points.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use eyre::Result;
use secrecy::{ExposeSecret as _, SecretString};
use tracing::{debug, error, warn};

use crate::aviation::FlightIdentifier;
use crate::aviation::types::{AdsbAircraftResponse, NearbyAircraft};
use twitch_1337_outbound::SendTraced as _;

use super::AviationClient;

/// Freshness equivalence window, in seconds. Position fixes whose `seen_pos`
/// falls in the same bucket are treated as equally fresh, so `rssi` decides.
const FRESH_WINDOW: f64 = 5.0;

/// Consecutive non-timeout retryable errors that trigger a cooldown park.
const ERROR_STREAK_PARK: u8 = 3;
/// Minimum spacing for aggregate ADS-B outage error logs.
const ADSB_AGGREGATE_OUTAGE_LOG_COOLDOWN: Duration = Duration::from_secs(60);

/// Per-backend health, index-aligned with `AviationClient::adsb_aggregators`.
pub(super) struct BackendHealth {
    /// Backend is available when `parked_until <= now`.
    pub(super) parked_until: Instant,
    /// Consecutive non-timeout retryable errors.
    pub(super) error_streak: u8,
    /// Last refusal reason that triggered a park; used to dedupe repeated WARN logs.
    pub(super) last_park_reason: Option<String>,
    /// Earliest next request to a backup aggregator.
    pub(super) next_backup_at: Instant,
}

/// Quantize `seen_pos` into a freshness bucket (lower = fresher). Missing,
/// negative, or non-finite values sort last — a bare `as u64` cast would
/// saturate negative/NaN to 0 (the freshest bucket) and let garbage win.
fn freshness_bucket(seen_pos: Option<f64>) -> u64 {
    match seen_pos {
        Some(s) if s.is_finite() && s >= 0.0 => (s / FRESH_WINDOW).floor() as u64,
        _ => u64::MAX,
    }
}

/// Pick the most-reliable copy of one aircraft: freshest `seen_pos` bucket,
/// then highest `rssi`. On a full tie, keeps the first element (callers push
/// in aggregator priority order, so the highest-priority backend wins).
#[expect(
    clippy::expect_used,
    reason = "merge_aircraft only builds groups by pushing an aircraft"
)]
fn pick_winner(group: Vec<NearbyAircraft>) -> NearbyAircraft {
    group
        .into_iter()
        .min_by(|a, b| {
            freshness_bucket(a.seen_pos)
                .cmp(&freshness_bucket(b.seen_pos))
                .then_with(|| {
                    b.rssi
                        .unwrap_or(f64::MIN)
                        .total_cmp(&a.rssi.unwrap_or(f64::MIN))
                })
        })
        .expect("group is never empty")
}

/// Union the per-backend aircraft lists into a coverage superset, deduping by
/// hex (case-insensitive key; the stored hex is left untouched) and keeping the
/// best copy of each. Hex-less aircraft are passed through unmerged. Output
/// order follows first-seen order across backends.
fn merge_aircraft(per_backend: Vec<Vec<NearbyAircraft>>) -> Vec<NearbyAircraft> {
    let mut groups: HashMap<String, Vec<NearbyAircraft>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut hexless: Vec<NearbyAircraft> = Vec::new();

    for backend in per_backend {
        for aircraft in backend {
            match aircraft.hex.as_deref() {
                Some(hex) if !hex.is_empty() => {
                    let key = hex.to_ascii_lowercase();
                    if !groups.contains_key(&key) {
                        order.push(key.clone());
                    }
                    groups.entry(key).or_default().push(aircraft);
                }
                _ => hexless.push(aircraft),
            }
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "every key in order was inserted into groups and is removed once"
    )]
    let mut merged: Vec<NearbyAircraft> = order
        .into_iter()
        .map(|key| pick_winner(groups.remove(&key).expect("key came from groups")))
        .collect();
    merged.extend(hexless);
    merged
}

#[derive(Clone)]
pub(in crate::aviation) struct AdsbAggregator {
    name: &'static str,
    base_url: String,
    api_key: Option<SecretString>,
    /// Set on a backup: asked only when the primaries return no aircraft, and
    /// at most once per interval.
    backup_interval: Option<Duration>,
}

impl AdsbAggregator {
    pub(in crate::aviation) fn readsb_v2(name: &'static str, base_url: String) -> Self {
        Self {
            name,
            base_url,
            api_key: None,
            backup_interval: None,
        }
    }

    pub(super) fn with_api_key(mut self, api_key: SecretString) -> Self {
        self.api_key = Some(api_key);
        self
    }

    pub(super) fn into_backup(mut self, interval: Duration) -> Self {
        self.backup_interval = Some(interval);
        self
    }
}

#[derive(Clone, Copy)]
enum AdsbEndpoint<'a> {
    Hex(&'a str),
    Callsign(&'a str),
}

impl AdsbEndpoint<'_> {
    fn kind(&self) -> &'static str {
        match self {
            Self::Hex(_) => "hex",
            Self::Callsign(_) => "callsign",
        }
    }

    fn url(&self, aggregator: &AdsbAggregator) -> String {
        let base = aggregator.base_url.trim_end_matches('/');
        match self {
            Self::Hex(hex) => format!("{base}/hex/{hex}"),
            Self::Callsign(callsign) => format!("{base}/callsign/{callsign}"),
        }
    }
}

#[derive(Debug)]
enum AdsbFetchError {
    /// HTTP 429 — back off this backend (cooldown park).
    RateLimited,
    /// HTTP 403 or another 4xx provider refusal. Body is intentionally omitted.
    ProviderRefused { status: u16 },
    /// Request timed out. Retryable, but NOT counted toward parking.
    Timeout(eyre::Report),
    /// Other retryable failure (5xx, connect-refused, parse error).
    Retryable(eyre::Report),
    /// Non-retryable send error.
    Fatal(eyre::Report),
}

type AdsbFetchResult = std::result::Result<AdsbAircraftResponse, AdsbFetchError>;

/// Which per-backend failure to log once the merge outcome is known.
#[derive(Debug, Clone, Copy)]
enum BackendFailure {
    Timeout,
    Retryable,
    Fatal,
}

/// Select an aircraft from an ambiguous callsign response. The tracked
/// aircraft's hex wins; otherwise the freshest position wins, with a missing
/// position sorted last. Full ties retain the backend's first entry.
fn select_callsign_aircraft(
    aircraft: Vec<NearbyAircraft>,
    preferred_hex: Option<&str>,
) -> Option<NearbyAircraft> {
    aircraft.into_iter().min_by(|a, b| {
        let a_preferred = preferred_hex.is_some_and(|hex| {
            a.hex
                .as_deref()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(hex))
        });
        let b_preferred = preferred_hex.is_some_and(|hex| {
            b.hex
                .as_deref()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(hex))
        });
        b_preferred.cmp(&a_preferred).then_with(|| {
            match (
                a.seen_pos.filter(|seen| seen.is_finite()),
                b.seen_pos.filter(|seen| seen.is_finite()),
            ) {
                (Some(a), Some(b)) => a.total_cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
        })
    })
}

impl AviationClient {
    /// Reserve a request to each backup that is not parked and may be asked again.
    fn claim_backups(&self) -> Vec<usize> {
        let now = Instant::now();
        let mut health = self.health.lock();
        self.adsb_aggregators
            .iter()
            .zip(health.iter_mut())
            .enumerate()
            .filter_map(|(i, (aggregator, h))| {
                let interval = aggregator.backup_interval?;
                if h.parked_until > now || h.next_backup_at > now {
                    return None;
                }
                h.next_backup_at = now + interval;
                Some(i)
            })
            .collect()
    }

    fn live_backend_indices(&self) -> Vec<usize> {
        let now = Instant::now();
        let health = self.health.lock();
        health
            .iter()
            .enumerate()
            .filter(|(_, h)| h.parked_until <= now)
            .map(|(i, _)| i)
            .collect()
    }

    fn park_backend(&self, index: usize, reason: &str) -> bool {
        let until = Instant::now() + self.adsb_cooldown;
        let mut health = self.health.lock();
        let Some(h) = health.get_mut(index) else {
            return false;
        };
        let should_warn = h.last_park_reason.as_deref() != Some(reason);
        h.parked_until = until;
        h.error_streak = 0;
        h.last_park_reason = Some(reason.to_owned());
        should_warn
    }

    fn record_success(&self, index: usize) {
        let mut health = self.health.lock();
        if let Some(h) = health.get_mut(index) {
            h.error_streak = 0;
            h.last_park_reason = None;
        }
    }

    /// Count a non-timeout retryable error; park the backend on the
    /// `ERROR_STREAK_PARK`-th consecutive one.
    fn record_retryable_error(&self, index: usize) {
        let until = Instant::now() + self.adsb_cooldown;
        let mut health = self.health.lock();
        if let Some(h) = health.get_mut(index) {
            h.error_streak = h.error_streak.saturating_add(1);
            if h.error_streak >= ERROR_STREAK_PARK {
                h.parked_until = until;
                h.error_streak = 0;
            }
        }
    }

    fn parked_backend_count(&self) -> usize {
        let now = Instant::now();
        let health = self.health.lock();
        health.iter().filter(|h| h.parked_until > now).count()
    }

    fn log_aggregate_adsb_outage(
        &self,
        endpoint_kind: &str,
        parked_backends: usize,
        last_provider_outcome: Option<&str>,
    ) {
        let now = Instant::now();
        let mut last_logged = self.last_adsb_aggregate_outage_log.lock();
        if last_logged.is_some_and(|previous| {
            now.duration_since(previous) < ADSB_AGGREGATE_OUTAGE_LOG_COOLDOWN
        }) {
            return;
        }
        *last_logged = Some(now);
        error!(
            endpoint_kind,
            configured_backends = self.adsb_aggregators.len(),
            parked_backends,
            last_provider_outcome,
            "all_backends_unavailable"
        );
    }

    #[cfg(test)]
    fn with_adsb_aggregator_timeout(mut self, timeout: Duration) -> Self {
        self.adsb_aggregator_timeout = timeout;
        self
    }

    #[cfg(test)]
    fn with_adsb_cooldown(mut self, cooldown: Duration) -> Self {
        self.adsb_cooldown = cooldown;
        self
    }

    async fn fetch_from(
        &self,
        indices: &[usize],
        endpoint: AdsbEndpoint<'_>,
    ) -> Vec<(usize, &'static str, AdsbFetchResult)> {
        futures_util::future::join_all(indices.iter().map(|&idx| {
            let aggregator = &self.adsb_aggregators[idx];
            let url = endpoint.url(aggregator);
            async move {
                let result = self.fetch_adsb_response_once(aggregator, &url).await;
                (idx, aggregator.name, result)
            }
        }))
        .await
    }

    async fn fetch_adsb_merged(&self, endpoint: AdsbEndpoint<'_>) -> Result<AdsbAircraftResponse> {
        if self.adsb_aggregators.is_empty() {
            return Err(eyre::eyre!("No ADS-B aggregators configured"));
        }

        let mut live = self.live_backend_indices();
        live.retain(|&idx| self.adsb_aggregators[idx].backup_interval.is_none());
        let mut results = self.fetch_from(&live, endpoint).await;
        let found = results
            .iter()
            .any(|(_, _, result)| result.as_ref().is_ok_and(|resp| !resp.aircraft.is_empty()));
        if !found {
            results.extend(self.fetch_from(&self.claim_backups(), endpoint).await);
        }
        if results.is_empty() {
            let configured_backends = self.adsb_aggregators.len();
            let parked_backends = self.parked_backend_count();
            self.log_aggregate_adsb_outage(endpoint.kind(), parked_backends, Some("all_parked"));
            return Err(eyre::eyre!(
                "all_backends_unavailable endpoint_kind={} configured_backends={} parked_backends={} last_provider_outcome=all_parked",
                endpoint.kind(),
                configured_backends,
                parked_backends
            ));
        }

        let mut per_backend: Vec<Vec<NearbyAircraft>> = Vec::new();
        let mut last_error: Option<eyre::Report> = None;
        let mut last_provider_outcome: Option<String> = None;
        // Backend failures whose log waits on the outcome (see below).
        let mut failures: Vec<(_, BackendFailure, eyre::Report)> = Vec::new();

        for (idx, name, result) in results {
            match result {
                Ok(resp) => {
                    debug!(
                        provider = name,
                        count = resp.aircraft.len(),
                        "Received aircraft from ADS-B aggregator"
                    );
                    self.record_success(idx);
                    per_backend.push(resp.aircraft);
                }
                Err(AdsbFetchError::RateLimited) => {
                    let should_warn = self.park_backend(idx, "rate_limited");
                    if should_warn {
                        warn!(
                            provider = name,
                            "ADS-B aggregator rate-limited (429); parking"
                        );
                    } else {
                        debug!(
                            provider = name,
                            "ADS-B aggregator rate-limited (429); parking"
                        );
                    }
                    last_provider_outcome = Some(format!("{name}:rate_limited:429"));
                    last_error = Some(eyre::eyre!("{name} returned 429"));
                }
                Err(AdsbFetchError::ProviderRefused { status }) if matches!(status, 401 | 403) => {
                    let should_warn = self.park_backend(idx, &format!("refused_{status}"));
                    if should_warn {
                        warn!(
                            provider = name,
                            status, "ADS-B aggregator refused request; parking"
                        );
                    } else {
                        debug!(
                            provider = name,
                            status, "ADS-B aggregator refused request; parking"
                        );
                    }
                    last_provider_outcome = Some(format!("{name}:refused_parked:{status}"));
                    last_error = Some(eyre::eyre!("{name} returned {status}"));
                }
                Err(AdsbFetchError::ProviderRefused { status }) => {
                    debug!(
                        provider = name,
                        status, "ADS-B aggregator returned client response"
                    );
                    // Any other 4xx still feeds the error streak so a backend
                    // persistently refusing requests eventually parks.
                    self.record_retryable_error(idx);
                    last_provider_outcome = Some(format!("{name}:client_response:{status}"));
                    last_error = Some(eyre::eyre!("{name} returned {status}"));
                }
                Err(AdsbFetchError::Timeout(error)) => {
                    last_provider_outcome = Some(format!("{name}:timeout"));
                    last_error = None;
                    failures.push((name, BackendFailure::Timeout, error));
                }
                Err(AdsbFetchError::Retryable(error)) => {
                    self.record_retryable_error(idx);
                    last_provider_outcome = Some(format!("{name}:retryable_error"));
                    last_error = None;
                    failures.push((name, BackendFailure::Retryable, error));
                }
                Err(AdsbFetchError::Fatal(error)) => {
                    last_provider_outcome = Some(format!("{name}:fatal_error"));
                    last_error = None;
                    failures.push((name, BackendFailure::Fatal, error));
                }
            }
        }

        if per_backend.is_empty() {
            // Total outage: the returned error is logged once by the poll
            // that handles it, so the per-backend failures stay unlogged.
            let last_error = last_error.or_else(|| failures.pop().map(|(_, _, error)| error));
            let parked_backends = self.parked_backend_count();
            self.log_aggregate_adsb_outage(
                endpoint.kind(),
                parked_backends,
                last_provider_outcome.as_deref(),
            );
            return Err(last_error
                .unwrap_or_else(|| eyre::eyre!("All ADS-B aggregators failed"))
                .wrap_err(format!(
                    "all_backends_unavailable endpoint_kind={} configured_backends={} parked_backends={} last_provider_outcome={}",
                    endpoint.kind(),
                    self.adsb_aggregators.len(),
                    parked_backends,
                    last_provider_outcome.as_deref().unwrap_or("unknown")
                )));
        }
        // Partial outage: the merge still succeeds, so each failed backend is
        // handled (and logged) here.
        for (name, failure, error) in failures {
            match failure {
                BackendFailure::Timeout => {
                    crate::log_handled!(warn, error, provider = name, "ADS-B aggregator timed out");
                }
                BackendFailure::Retryable => {
                    crate::log_handled!(warn, error, provider = name, "ADS-B aggregator failed");
                }
                BackendFailure::Fatal => {
                    crate::log_handled!(
                        warn,
                        error,
                        provider = name,
                        "ADS-B aggregator fatal; continuing"
                    );
                }
            }
        }

        Ok(AdsbAircraftResponse {
            aircraft: merge_aircraft(per_backend),
        })
    }

    async fn fetch_adsb_response_once(
        &self,
        aggregator: &AdsbAggregator,
        url: &str,
    ) -> AdsbFetchResult {
        let mut request = self.http.get(url).timeout(self.adsb_aggregator_timeout);
        if let Some(api_key) = &aggregator.api_key {
            request = request.header("X-Api-Key", api_key.expose_secret());
        }
        let resp = request.send_traced().await.map_err(|e| {
            let error = eyre::eyre!("Failed to send request to {}: {e}", aggregator.name);
            if e.is_timeout() {
                AdsbFetchError::Timeout(error)
            } else if e.is_connect() {
                AdsbFetchError::Retryable(error)
            } else {
                // Only known-retryable transport failures (timeout, connect) get
                // retried; all other send errors are treated as fatal.
                AdsbFetchError::Fatal(error)
            }
        })?;

        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(AdsbFetchError::RateLimited);
        }
        // FlyItalyADSB, the one with a key, documents 404 for an aircraft it
        // does not see now.
        if status == reqwest::StatusCode::NOT_FOUND && aggregator.api_key.is_some() {
            return Ok(AdsbAircraftResponse {
                aircraft: Vec::new(),
            });
        }
        if status.is_client_error() {
            return Err(AdsbFetchError::ProviderRefused {
                status: status.as_u16(),
            });
        }
        if !status.is_success() {
            return Err(AdsbFetchError::Retryable(eyre::eyre!(
                "{} returned {status}",
                aggregator.name
            )));
        }

        resp.json().await.map_err(|error| {
            AdsbFetchError::Retryable(
                eyre::Report::from(error)
                    .wrap_err(format!("Failed to parse {} response", aggregator.name)),
            )
        })
    }

    pub async fn get_aircraft_by_hex(&self, hex: &str) -> Result<Option<NearbyAircraft>> {
        debug!(hex = %hex, "Fetching aircraft by hex from ADS-B aggregators");

        let resp = self.fetch_adsb_merged(AdsbEndpoint::Hex(hex)).await?;

        Ok(resp.aircraft.into_iter().next())
    }

    /// Skips the lookup (`Ok(None)`) for a callsign outside the ICAO charset:
    /// feed values are untrusted and land in the URL path.
    pub async fn get_aircraft_by_callsign(
        &self,
        callsign: &str,
        preferred_hex: Option<&str>,
    ) -> Result<Option<NearbyAircraft>> {
        if !FlightIdentifier::is_valid_callsign(callsign) {
            debug!(callsign = %callsign, "Skipping ADS-B lookup for invalid callsign");
            return Ok(None);
        }
        debug!(callsign = %callsign, "Fetching aircraft by callsign from ADS-B aggregators");

        let resp = self
            .fetch_adsb_merged(AdsbEndpoint::Callsign(callsign))
            .await?;

        let candidate_count = resp.aircraft.len();
        if candidate_count > 1 {
            debug!(
                callsign = %callsign,
                candidate_count,
                "Multiple aircraft matched ADS-B callsign lookup"
            );
        }
        Ok(select_callsign_aircraft(resp.aircraft, preferred_hex))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_client_with_aggregators(adsb_aggregators: Vec<AdsbAggregator>) -> AviationClient {
        crate::install_crypto_provider();
        AviationClient::new_with_adsb_aggregators(
            adsb_aggregators,
            "http://adsbdb.test".to_string(),
            twitch_1337_outbound::client().build().unwrap(),
        )
    }

    fn aircraft_response(flight: &str) -> serde_json::Value {
        serde_json::json!({
            "ac": [{
                "hex": "3c6589",
                "flight": flight,
                "alt_baro": 35000,
                "lat": 50.0,
                "lon": 8.5
            }],
            "ctime": 0,
            "now": 0,
            "total": 1
        })
    }

    #[tokio::test]
    async fn adsb_falls_back_from_5xx_to_next_aggregator() {
        let (primary, backup) = tokio::join!(MockServer::start(), MockServer::start());

        Mock::given(method("GET"))
            .and(path("/hex/3c6589"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&primary)
            .await;

        Mock::given(method("GET"))
            .and(path("/hex/3c6589"))
            .respond_with(ResponseTemplate::new(200).set_body_json(aircraft_response("DLH1234")))
            .mount(&backup)
            .await;

        let client = test_client_with_aggregators(vec![
            AdsbAggregator::readsb_v2("primary", primary.uri()),
            AdsbAggregator::readsb_v2("backup", backup.uri()),
        ]);

        let aircraft = client
            .get_aircraft_by_hex("3c6589")
            .await
            .expect("lookup succeeds through fallback")
            .expect("aircraft returned");

        assert_eq!(aircraft.flight.as_deref(), Some("DLH1234"));
        assert_eq!(primary.received_requests().await.unwrap().len(), 1);
        assert_eq!(backup.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn adsb_callsign_lookup_prefers_freshest_position() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/callsign/DLH1234"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ac": [
                    {"hex": "aaa111", "flight": "DLH1234", "seen_pos": 30.0},
                    {"hex": "bbb222", "flight": "DLH1234", "seen_pos": 2.0}
                ]
            })))
            .mount(&server)
            .await;
        let client =
            test_client_with_aggregators(vec![AdsbAggregator::readsb_v2("primary", server.uri())]);

        let aircraft = client
            .get_aircraft_by_callsign("DLH1234", None)
            .await
            .expect("lookup succeeds")
            .expect("aircraft returned");

        assert_eq!(aircraft.hex.as_deref(), Some("bbb222"));
    }

    #[test]
    fn adsb_response_accepts_aircraft_alias() {
        let response: AdsbAircraftResponse = serde_json::from_value(serde_json::json!({
            "aircraft": [{
                "hex": "3c6589",
                "flight": "DLH1234",
                "alt_baro": 35000
            }]
        }))
        .unwrap();

        assert_eq!(response.aircraft.len(), 1);
        assert_eq!(response.aircraft[0].flight.as_deref(), Some("DLH1234"));
    }

    fn ac(hex: Option<&str>, seen_pos: Option<f64>, rssi: Option<f64>) -> NearbyAircraft {
        NearbyAircraft {
            hex: hex.map(str::to_owned),
            flight: None,
            r: None,
            t: None,
            alt_baro: None,
            lat: None,
            lon: None,
            gs: None,
            baro_rate: None,
            geom_rate: None,
            squawk: None,
            nav_modes: None,
            rssi,
            seen_pos,
        }
    }

    #[test]
    fn callsign_selection_prefers_matching_known_hex() {
        let selected = select_callsign_aircraft(
            vec![
                ac(Some("aaa111"), Some(1.0), None),
                ac(Some("bbb222"), Some(30.0), None),
            ],
            Some("BBB222"),
        )
        .expect("one aircraft is selected");

        assert_eq!(selected.hex.as_deref(), Some("bbb222"));
    }

    #[test]
    fn callsign_selection_sorts_missing_or_non_finite_position_last() {
        for bad in [
            None,
            Some(f64::NAN),
            Some(-f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            for aircraft in [
                vec![
                    ac(Some("aaa111"), bad, None),
                    ac(Some("bbb222"), Some(30.0), None),
                ],
                vec![
                    ac(Some("bbb222"), Some(30.0), None),
                    ac(Some("aaa111"), bad, None),
                ],
            ] {
                let selected = select_callsign_aircraft(aircraft, None).expect("one aircraft");
                assert_eq!(selected.hex.as_deref(), Some("bbb222"), "{bad:?}");
            }
        }
    }

    #[test]
    fn callsign_selection_uses_freshness_when_known_hex_is_not_returned() {
        let selected = select_callsign_aircraft(
            vec![
                ac(Some("aaa111"), Some(30.0), None),
                ac(Some("bbb222"), Some(2.0), None),
            ],
            Some("ccc333"),
        )
        .expect("one aircraft is selected");

        assert_eq!(selected.hex.as_deref(), Some("bbb222"));
    }

    #[test]
    fn merge_keeps_the_better_copy() {
        // (seen_pos, rssi) of the first and the second backend's copy.
        for (label, first, second, winner) in [
            (
                "the fresher copy beats a stronger signal",
                (Some(1.0), -30.0),
                (Some(30.0), -5.0),
                0,
            ),
            (
                "rssi breaks a freshness tie",
                (Some(1.0), -30.0),
                (Some(2.0), -5.0),
                1,
            ),
            (
                "missing seen_pos loses",
                (None, -1.0),
                (Some(10.0), -30.0),
                1,
            ),
            (
                "negative seen_pos loses",
                (Some(-1.0), -1.0),
                (Some(10.0), -30.0),
                1,
            ),
            (
                "NaN seen_pos loses",
                (Some(f64::NAN), -1.0),
                (Some(10.0), -30.0),
                1,
            ),
            (
                "infinite seen_pos loses",
                (Some(f64::INFINITY), -1.0),
                (Some(10.0), -30.0),
                1,
            ),
            (
                "a full tie keeps the first backend",
                (Some(1.0), -10.0),
                (Some(1.0), -10.0),
                0,
            ),
        ] {
            let copies = [("FIRST", first), ("SECOND", second)].map(|(name, (seen_pos, rssi))| {
                NearbyAircraft {
                    flight: Some(name.to_owned()),
                    ..ac(Some("aaa111"), seen_pos, Some(rssi))
                }
            });
            let expected = copies[winner].clone();
            let merged = merge_aircraft(copies.map(|copy| vec![copy]).into());
            assert_eq!(merged.len(), 1, "{label}");
            assert_eq!(merged[0].flight, expected.flight, "{label}");
            assert_eq!(merged[0].seen_pos, expected.seen_pos, "{label}");
            assert_eq!(merged[0].rssi, expected.rssi, "{label}");
        }
    }

    #[test]
    fn merge_dedups_case_insensitively_but_keeps_original_case() {
        let merged = merge_aircraft(vec![
            vec![ac(Some("3C6589"), Some(1.0), Some(-5.0))],
            vec![ac(Some("3c6589"), Some(30.0), Some(-50.0))],
        ]);
        assert_eq!(merged.len(), 1, "different-case hex must dedup");
        assert_eq!(
            merged[0].hex.as_deref(),
            Some("3C6589"),
            "stored hex unchanged"
        );
    }

    #[test]
    fn merge_keeps_hexless_aircraft() {
        let merged = merge_aircraft(vec![vec![
            ac(Some("aaa111"), Some(1.0), Some(-10.0)),
            ac(None, Some(1.0), Some(-10.0)),
        ]]);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn health_parks_and_restores() {
        let client = test_client_with_aggregators(vec![
            AdsbAggregator::readsb_v2("a", "http://a.test".to_owned()),
            AdsbAggregator::readsb_v2("b", "http://b.test".to_owned()),
        ])
        .with_adsb_cooldown(Duration::from_millis(50));

        client.park_backend(0, "forbidden_403");
        assert_eq!(client.live_backend_indices(), vec![1]);

        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(client.live_backend_indices(), vec![0, 1]);
    }

    #[test]
    fn health_repeat_refusal_does_not_relog() {
        let client = test_client_with_aggregators(vec![AdsbAggregator::readsb_v2(
            "a",
            "http://a.test".to_owned(),
        )])
        .with_adsb_cooldown(Duration::from_secs(60));

        assert!(client.park_backend(0, "forbidden_403"));
        assert!(!client.park_backend(0, "forbidden_403"));
        client.record_success(0);
        assert!(client.park_backend(0, "forbidden_403"));
        assert!(client.park_backend(0, "rate_limited"));
    }

    #[test]
    fn health_success_resets_error_streak() {
        let client = test_client_with_aggregators(vec![AdsbAggregator::readsb_v2(
            "a",
            "http://a.test".to_owned(),
        )]);
        client.record_retryable_error(0);
        client.record_retryable_error(0);
        client.record_success(0);
        client.record_retryable_error(0);
        client.record_retryable_error(0);
        assert_eq!(
            client.live_backend_indices(),
            vec![0],
            "streak reset by success → 2 fresh errors don't park"
        );
    }

    #[tokio::test]
    async fn merged_query_parks_backend_on_429_401_and_403() {
        for status in [429, 401, 403] {
            let (a, b) = tokio::join!(MockServer::start(), MockServer::start());
            Mock::given(method("GET"))
                .and(path("/hex/3c6589"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&a)
                .await;
            Mock::given(method("GET"))
                .and(path("/hex/3c6589"))
                .respond_with(ResponseTemplate::new(200).set_body_json(aircraft_response("DLH1")))
                .mount(&b)
                .await;

            let client = test_client_with_aggregators(vec![
                AdsbAggregator::readsb_v2("a", a.uri()),
                AdsbAggregator::readsb_v2("b", b.uri()),
            ])
            .with_adsb_cooldown(Duration::from_secs(60));

            let first = client.get_aircraft_by_hex("3c6589").await.unwrap().unwrap();
            assert_eq!(first.flight.as_deref(), Some("DLH1"));
            let _ = client.get_aircraft_by_hex("3c6589").await.unwrap();
            assert_eq!(
                a.received_requests().await.unwrap().len(),
                1,
                "{status}: A parked"
            );
            assert_eq!(b.received_requests().await.unwrap().len(), 2);
        }
    }

    /// adsb.lol allows 500 requests a day.
    #[tokio::test]
    async fn backup_is_asked_only_on_a_primary_miss_and_once_per_interval() {
        let (primary, backup) = tokio::join!(MockServer::start(), MockServer::start());
        for hex in ["3c6589", "aaa111"] {
            Mock::given(method("GET"))
                .and(path(format!("/hex/{hex}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(aircraft_response("DLH1")))
                .mount(if hex == "3c6589" { &primary } else { &backup })
                .await;
        }
        // Keyed: any other aircraft is a 404, which is a miss.
        let client = test_client_with_aggregators(vec![
            AdsbAggregator::readsb_v2("primary", primary.uri())
                .with_api_key(SecretString::new("key".into())),
            AdsbAggregator::readsb_v2("backup", backup.uri()).into_backup(Duration::from_secs(60)),
        ]);
        for (hex, found, backup_requests) in [
            ("3c6589", true, 0),
            ("aaa111", true, 1),
            ("aaa111", false, 1),
            ("3c6589", true, 1),
        ] {
            let aircraft = client.get_aircraft_by_hex(hex).await.unwrap();
            assert_eq!(aircraft.is_some(), found, "{hex}");
            assert_eq!(
                backup.received_requests().await.unwrap().len(),
                backup_requests,
                "{hex}"
            );
        }
    }

    #[tokio::test]
    async fn merged_query_streak_parks_backend_on_persistent_4xx() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/hex/3c6589"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client =
            test_client_with_aggregators(vec![AdsbAggregator::readsb_v2("only", server.uri())])
                .with_adsb_cooldown(Duration::from_secs(60));

        // A non-403 4xx must feed the error streak like any other failure, so a
        // backend that keeps returning it parks after ERROR_STREAK_PARK strikes
        // and is no longer queried.
        for _ in 0..(ERROR_STREAK_PARK + 1) {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "only the error-streak side effect is under test; the 4xx error is expected"
            )]
            let _ = client.get_aircraft_by_hex("3c6589").await;
        }

        assert_eq!(
            server.received_requests().await.unwrap().len(),
            ERROR_STREAK_PARK as usize,
            "non-403 4xx parks the backend after the streak threshold"
        );
    }

    #[tokio::test]
    async fn merged_query_timeout_does_not_park() {
        let (slow, fast) = tokio::join!(MockServer::start(), MockServer::start());
        Mock::given(method("GET"))
            .and(path("/hex/3c6589"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(500))
                    .set_body_json(aircraft_response("SLOW")),
            )
            .mount(&slow)
            .await;
        Mock::given(method("GET"))
            .and(path("/hex/3c6589"))
            .respond_with(ResponseTemplate::new(200).set_body_json(aircraft_response("FAST")))
            .mount(&fast)
            .await;

        let client = test_client_with_aggregators(vec![
            AdsbAggregator::readsb_v2("slow", slow.uri()),
            AdsbAggregator::readsb_v2("fast", fast.uri()),
        ])
        .with_adsb_aggregator_timeout(Duration::from_millis(50));

        for _ in 0..3 {
            let _ = client.get_aircraft_by_hex("3c6589").await.unwrap();
        }
        let _ = client.get_aircraft_by_hex("3c6589").await.unwrap();
        assert_eq!(
            slow.received_requests().await.unwrap().len(),
            4,
            "timeouts must not park the backend"
        );
    }

    #[tokio::test]
    async fn merged_query_all_backends_parked_skips_requests() {
        let (a, b) = tokio::join!(MockServer::start(), MockServer::start());
        for server in [&a, &b] {
            Mock::given(method("GET"))
                .and(path("/hex/3c6589"))
                .respond_with(ResponseTemplate::new(403).set_body_string("forbidden secret body"))
                .mount(server)
                .await;
        }

        let client = test_client_with_aggregators(vec![
            AdsbAggregator::readsb_v2("a", a.uri()),
            AdsbAggregator::readsb_v2("b", b.uri()),
        ])
        .with_adsb_cooldown(Duration::from_secs(60));

        let first = client.get_aircraft_by_hex("3c6589").await.unwrap_err();
        assert!(!format!("{first:?}").contains("forbidden secret body"));
        assert!(client.get_aircraft_by_hex("3c6589").await.is_err());
        for server in [&a, &b] {
            assert_eq!(server.received_requests().await.unwrap().len(), 1, "parked");
        }
    }
}
