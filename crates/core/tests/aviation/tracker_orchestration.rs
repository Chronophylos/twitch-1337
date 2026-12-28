use super::common;

use std::sync::Arc;
use std::time::Duration;

use common::{fake_adsb_provider::FakeAdsbProvider, fake_clock::FakeClock, fake_transport};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;
use twitch_1337_core::aviation::tracker::{
    FlightIdentifier, FlightTrackerState, TargetConfirmation, TrackedFlight, TrackerCommand,
    poll_all_flights_with_commands, run_flight_tracker,
};
use twitch_1337_core::aviation::{AltBaro, AviationClient, NearbyAircraft};
use twitch_1337_core::lifecycle::Lifecycle;
use twitch_1337_core::settings::{Settings, SettingsHandle};
use twitch_1337_core::twitch::ChatSender;
use twitch_irc::ClientConfig;
use twitch_irc::login::StaticLoginCredentials;
use wiremock::matchers::path_regex;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn dt(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Pending flight tracked by its assigned hex `3C6589`, callsign not yet known.
fn hex_tracked_flight(now: Timestamp) -> TrackedFlight {
    TrackedFlight {
        identifier: FlightIdentifier::Hex("3C6589".to_string()),
        callsign: None,
        alias_callsigns: Vec::new(),
        hex: Some("3C6589".to_string()),
        ..crate::pending_flight(now)
    }
}

fn cruise_aircraft() -> NearbyAircraft {
    NearbyAircraft {
        hex: Some("3C6589".to_string()),
        flight: Some("DLH1234".to_string()),
        r: None,
        t: Some("A320".to_string()),
        alt_baro: Some(AltBaro::Feet(35_000)),
        lat: Some(50.0),
        lon: Some(8.5),
        gs: Some(450.0),
        baro_rate: Some(0),
        geom_rate: None,
        squawk: Some("1000".to_string()),
        nav_modes: None,
        rssi: None,
        seen_pos: None,
    }
}

async fn chat_sender() -> Arc<ChatSender<fake_transport::FakeTransport, StaticLoginCredentials>> {
    let _transport = fake_transport::install().await;
    let client_cfg = ClientConfig::new_simple(StaticLoginCredentials::new(
        "bot".to_owned(),
        Some("test-token".to_owned()),
    ));
    let (_incoming, client) = twitch_irc::TwitchIRCClient::<
        fake_transport::FakeTransport,
        StaticLoginCredentials,
    >::new(client_cfg);
    let client = Arc::new(client);
    client.join("test_channel".to_string()).expect("join");
    ChatSender::new(client, None)
}

#[tokio::test]
async fn poll_all_flights_applies_position_and_route_from_fake_provider() {
    let now = dt("2026-04-18T12:00:00Z");
    let clock = FakeClock::new(now);
    let data_dir = TempDir::new().unwrap();

    let mut state = FlightTrackerState {
        flights: vec![hex_tracked_flight(now)],
        flight_info_cache: Vec::new(),
        unsaved: false,
    };

    let provider = FakeAdsbProvider::new()
        .insert_hex("3C6589", cruise_aircraft())
        .insert_route("DLH1234", "FRA", "MUC");

    let sender = chat_sender().await;

    poll_all_flights_with_commands(
        &mut state,
        &sender,
        "test_channel",
        &provider,
        data_dir.path(),
        clock.as_ref(),
        None,
    )
    .await;

    let flight = &state.flights[0];
    assert_eq!(
        flight.target_confirmation,
        TargetConfirmation::InferredByAssignedHex,
        "hex poll should confirm the assigned aircraft"
    );
    assert_eq!(flight.callsign.as_deref(), Some("DLH1234"));
    assert_eq!(flight.altitude_ft, Some(35_000));
    assert_eq!(
        flight.route,
        Some(("FRA".to_string(), "MUC".to_string())),
        "route followup should resolve via the fake provider"
    );
    assert!(flight.last_seen.is_some());
    assert!(
        flight
            .hex
            .as_deref()
            .is_some_and(|hex| hex.eq_ignore_ascii_case("3C6589"))
    );
}

/// Without the retry, a restart brings back the removed flight: with none
/// left, nothing else wakes the tracker to rewrite the file.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixtures seed files directly"
)]
async fn failed_save_is_retried_after_the_last_flight_is_gone() {
    twitch_1337_core::install_crypto_provider();
    let now = dt("2026-04-18T12:00:00Z");
    let clock = FakeClock::new(now);
    let data_dir = TempDir::new().unwrap();
    let file = data_dir.path().join("flights.ron");
    // Departs too far ahead to be polled, so the test makes no request.
    let state = FlightTrackerState {
        flights: vec![TrackedFlight {
            scheduled_departure_at: Some(now + SignedDuration::from_hours(10)),
            ..crate::pending_flight(now)
        }],
        ..FlightTrackerState::default()
    };
    tokio::fs::write(&file, ron::ser::to_string(&state).unwrap())
        .await
        .unwrap();

    let unused = || "http://127.0.0.1:9".to_string();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let lifecycle = Lifecycle::new();
    let tracker_task = tokio::spawn(run_flight_tracker(
        rx,
        chat_sender().await,
        "test_channel".to_string(),
        AviationClient::new_with_base_url(
            unused(),
            unused(),
            twitch_1337_outbound::client().build().unwrap(),
        ),
        SettingsHandle::from_settings(Settings::compiled_defaults()),
        data_dir.path().to_path_buf(),
        clock.clone(),
        lifecycle.clone(),
    ));
    // An answer means the file was loaded.
    let (reply, snapshot) = oneshot::channel();
    tx.send(TrackerCommand::Snapshot { reply }).await.unwrap();
    assert_eq!(snapshot.await.unwrap().len(), 1);

    // A directory in the file's place fails the rename.
    tokio::fs::remove_file(&file).await.unwrap();
    tokio::fs::create_dir(&file).await.unwrap();
    let (reply, removed) = oneshot::channel();
    tx.send(TrackerCommand::DeleteFromWeb {
        identifier: "DLH1234".to_string(),
        reply,
    })
    .await
    .unwrap();
    assert_eq!(removed.await.unwrap().as_deref(), Some("DLH1234"));
    // Let the immediate retry fail too, so that the timed one has to write.
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::fs::remove_dir(&file).await.unwrap();

    let saved = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            clock.advance(SignedDuration::from_secs(30));
            if let Ok(saved) = tokio::fs::read_to_string(&file).await {
                break saved;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the failed write is retried");
    let saved: FlightTrackerState = ron::from_str(&saved).unwrap();
    assert!(saved.flights.is_empty());

    lifecycle.request_graceful_stop();
    tokio::time::timeout(Duration::from_secs(5), tracker_task)
        .await
        .expect("tracker should shut down")
        .unwrap()
        .unwrap();
}

/// A stop in the middle of a poll cycle must leave the file as it was, so that the next start announces what this cycle could not.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixtures seed files directly"
)]
async fn a_ping_change_during_a_cancelled_cycle_saves_nothing_of_it() {
    twitch_1337_core::install_crypto_provider();
    let now = dt("2026-04-18T12:00:00Z");
    let data_dir = TempDir::new().unwrap();
    let file = data_dir.path().join("flights.ron");
    let adsb = MockServer::start().await;
    let mut state = FlightTrackerState::default();
    for (hex, callsign) in [("3C6581", "DLH1"), ("3C6582", "DLH2")] {
        state.flights.push(TrackedFlight {
            identifier: FlightIdentifier::Hex(hex.to_string()),
            hex: Some(hex.to_string()),
            ..hex_tracked_flight(now)
        });
        Mock::given(path_regex(format!("(?i){hex}$")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ac": [{ "hex": hex, "flight": callsign, "alt_baro": 35_000, "gs": 450.0, "lat": 50.0, "lon": 8.5 }],
                "ctime": 0, "now": 0, "total": 1
            })))
            .mount(&adsb)
            .await;
    }
    tokio::fs::write(&file, ron::ser::to_string(&state).unwrap())
        .await
        .unwrap();
    // The first route lookup leaves time to queue the command, the second one hangs.
    let routes = MockServer::start().await;
    Mock::given(path_regex("^/callsign/"))
        .respond_with(ResponseTemplate::new(404).set_delay(Duration::from_millis(500)))
        .up_to_n_times(1)
        .mount(&routes)
        .await;
    Mock::given(path_regex("^/callsign/"))
        .respond_with(ResponseTemplate::new(404).set_delay(Duration::from_secs(600)))
        .mount(&routes)
        .await;
    let lookups = async |n: usize| {
        tokio::time::timeout(Duration::from_secs(10), async {
            while routes.received_requests().await.unwrap().len() < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("route lookup");
    };

    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let lifecycle = Lifecycle::new();
    let tracker_task = tokio::spawn(run_flight_tracker(
        rx,
        chat_sender().await,
        "test_channel".to_string(),
        AviationClient::new_with_base_url(
            adsb.uri(),
            routes.uri(),
            twitch_1337_outbound::client().build().unwrap(),
        ),
        SettingsHandle::from_settings(Settings::compiled_defaults()),
        data_dir.path().to_path_buf(),
        FakeClock::new(now),
        lifecycle.clone(),
    ));
    lookups(1).await;
    let (reply, answer) = oneshot::channel();
    tx.send(TrackerCommand::SetArrivalPing {
        identifier: "3C6581".to_string(),
        requested_by_id: "1001".to_string(),
        ping: true,
        reply,
    })
    .await
    .unwrap();
    lookups(2).await;
    lifecycle.request_graceful_stop();
    tokio::time::timeout(Duration::from_secs(4), tracker_task)
        .await
        .expect("tracker should shut down")
        .unwrap()
        .unwrap();

    assert!(
        answer.await.is_err(),
        "a dropped change must not be confirmed"
    );
    let saved: FlightTrackerState =
        ron::from_str(&tokio::fs::read_to_string(&file).await.unwrap()).unwrap();
    assert!(saved.flights.iter().all(|f| f.last_seen.is_none()));
}
