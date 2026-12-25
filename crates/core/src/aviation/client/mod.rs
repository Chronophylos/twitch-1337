//! HTTP client for ADS-B aggregators (adsb.fi, FlyItalyADSB, adsb.lol), adsbdb and
//! Aviationstack.
//!
//! The single shared `AviationClient` (struct + constructors below) talks to
//! three distinct upstreams, one per submodule:
//! - `adsb`: position aggregation (primary aggregators, rationed backup,
//!   backend health, merge).
//! - `adsbdb`: route/airline lookup + IATA→ICAO callsign resolution.
//! - `aviationstack`: flight-metadata enrichment.

mod adsb;
mod adsbdb;
mod aviationstack;
mod provider;

pub use provider::AdsbProvider;

use std::sync::Arc;
use std::time::{Duration, Instant};

use eyre::{Result, WrapErr as _};
use parking_lot::Mutex;
use secrecy::SecretString;

use adsb::{AdsbAggregator, BackendHealth};
use aviationstack::AviationstackConfig;

const ADSBDB_BASE_URL: &str = "https://api.adsbdb.com/v0";
const ADSBDB_HOST: &str = "api.adsbdb.com";
const ADSBFI_BASE_URL: &str = "https://opendata.adsb.fi/api/v2";
const FLYITALYADSB_BASE_URL: &str = "https://api.flyitalyadsb.com/api/aircraft/v2";
const ADSBLOL_BASE_URL: &str = "https://api.adsb.lol/v2";
/// Shortest time between two requests to adsb.lol, which allows 500 a day per
/// IP without a key.
const ADSBLOL_INTERVAL: Duration = Duration::from_secs(180);
const ADSB_AGGREGATOR_TIMEOUT: Duration = Duration::from_secs(2);

/// Cooldown duration a backend is parked for after a 429 or error streak.
const ADSB_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct AviationClient {
    http: reqwest::Client,
    adsb_aggregators: Vec<AdsbAggregator>,
    adsb_aggregator_timeout: Duration,
    adsbdb_base_url: String,
    aviationstack: Option<AviationstackConfig>,
    adsb_cooldown: Duration,
    health: Arc<Mutex<Vec<BackendHealth>>>,
    last_adsb_aggregate_outage_log: Arc<Mutex<Option<Instant>>>,
}

impl AviationClient {
    pub fn new() -> Result<Self> {
        let http = twitch_1337_outbound::client()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            // adsbdb only: ADS-B falls back to another provider, aviationstack
            // has a request quota.
            .retry(twitch_1337_outbound::retry_reads(Some(ADSBDB_HOST)))
            .build()
            .wrap_err("Failed to build aviation HTTP client")?;
        Ok(Self::new_with_adsb_aggregators(
            Self::default_adsb_aggregators(),
            ADSBDB_BASE_URL.to_owned(),
            http,
        ))
    }

    pub fn new_with_base_url(
        adsb_base_url: String,
        adsbdb_base_url: String,
        http_client: reqwest::Client,
    ) -> Self {
        Self::new_with_adsb_aggregators(
            vec![AdsbAggregator::readsb_v2("adsb.lol", adsb_base_url)],
            adsbdb_base_url,
            http_client,
        )
    }

    pub(super) fn new_with_adsb_aggregators(
        adsb_aggregators: Vec<AdsbAggregator>,
        adsbdb_base_url: String,
        http_client: reqwest::Client,
    ) -> Self {
        let now = Instant::now();
        let health = adsb_aggregators
            .iter()
            .map(|_| BackendHealth {
                parked_until: now,
                error_streak: 0,
                last_park_reason: None,
                next_backup_at: now,
            })
            .collect();
        Self {
            http: http_client,
            adsb_aggregators,
            adsb_aggregator_timeout: ADSB_AGGREGATOR_TIMEOUT,
            adsbdb_base_url,
            aviationstack: None,
            adsb_cooldown: ADSB_COOLDOWN,
            health: Arc::new(Mutex::new(health)),
            last_adsb_aggregate_outage_log: Arc::new(Mutex::new(None)),
        }
    }

    fn default_adsb_aggregators() -> Vec<AdsbAggregator> {
        vec![
            AdsbAggregator::readsb_v2("adsb.fi", ADSBFI_BASE_URL.to_owned()),
            AdsbAggregator::readsb_v2("adsb.lol", ADSBLOL_BASE_URL.to_owned())
                .into_backup(ADSBLOL_INTERVAL),
        ]
    }

    /// Add FlyItalyADSB as a second primary aggregator.
    pub fn with_flyitalyadsb(mut self, api_key: SecretString) -> Self {
        self.adsb_aggregators.push(
            AdsbAggregator::readsb_v2("FlyItalyADSB", FLYITALYADSB_BASE_URL.to_owned())
                .with_api_key(api_key),
        );
        self.health.lock().push(BackendHealth {
            parked_until: Instant::now(),
            error_streak: 0,
            last_park_reason: None,
            next_backup_at: Instant::now(),
        });
        self
    }

    /// Enable Aviationstack flight-metadata enrichment.
    ///
    /// `api_key` comes from the bootstrap secret in config.toml.
    /// `base_url` and `timeout_secs` come from the dashboard settings store.
    /// Passing `None` for `api_key` disables Aviationstack enrichment.
    pub fn with_aviationstack(
        mut self,
        api_key: Option<SecretString>,
        base_url: String,
        timeout_secs: u64,
    ) -> Self {
        self.aviationstack = api_key.map(|key| AviationstackConfig {
            api_key: key,
            base_url,
            timeout_secs,
        });
        self
    }

    pub fn aviationstack_enabled(&self) -> bool {
        self.aviationstack.is_some()
    }
}
