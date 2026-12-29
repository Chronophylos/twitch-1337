use super::common;
use twitch_1337_core as twitch_1337;

use std::time::Duration;

use common::{TestBot, TestBotBuilder, fake_clock::FakeClock, fake_transport};
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use serde_json::{Value, json};
use twitch_1337::aviation::AviationClient;
use twitch_1337::aviation::tracker::{
    FlightIdentifier, FlightPhase, FlightTrackerState, HexSource, TargetConfirmation,
    TrackedFlight, TrackerCommand, commands::msg as tracker_msg, format::msg as format_msg,
    run_flight_tracker,
};
use twitch_1337::commands::reply_emotes::msg as reply_msg;
use twitch_1337::config::AviationstackBootstrap;
use twitch_1337::lifecycle::Lifecycle;
use twitch_1337::settings::{Settings, SettingsHandle, SettingsOverrides};
use twitch_1337::twitch::ChatSender;
use twitch_irc::ClientConfig;
use twitch_irc::login::StaticLoginCredentials;
use wiremock::matchers::{method, path, path_regex, query_param};
use wiremock::{Mock, ResponseTemplate};

fn enable_aviationstack(config: &mut twitch_1337::config::Configuration) {
    // Only the secret api_key lives in the bootstrap config; enabled/base_url/
    // timeout_secs are runtime settings that the test supplies via overrides.
    config.aviationstack = Some(AviationstackBootstrap {
        api_key: SecretString::new("test-key".into()),
    });
}

fn set_aviationstack_enabled(o: &mut SettingsOverrides) {
    o.aviationstack.enabled = Some(true);
}

/// A bot with Aviationstack configured and enabled.
async fn aviationstack_bot() -> TestBot {
    TestBotBuilder::new()
        .with_config(enable_aviationstack)
        .with_settings(set_aviationstack_enabled)
        .spawn()
        .await
}

/// GET `p` answers 200 with `body`.
fn get(p: &str, body: Value) -> Mock {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
}

/// ADS-B answer listing `ac`.
fn adsb(ac: &[Value]) -> Value {
    json!({ "ac": ac, "ctime": 0, "now": 0, "total": ac.len() })
}

/// One ADS-B aircraft `hex` broadcasting `callsign`.
fn aircraft(hex: &str, callsign: Option<&str>, alt_baro: Value, gs: f64, baro_rate: i64) -> Value {
    json!({
        "hex": hex, "flight": callsign, "alt_baro": alt_baro, "gs": gs,
        "baro_rate": baro_rate, "lat": 52.3, "lon": 13.4, "squawk": "1000"
    })
}

fn cruising(hex: &str, callsign: &str) -> Value {
    aircraft(hex, Some(callsign), json!(35000), 450.0, 0)
}

/// Aviationstack `/flights` lookup by `param` (`flight_iata`/`flight_icao`).
fn aviationstack(param: &str, value: &str, flight: Value) -> Mock {
    Mock::given(method("GET"))
        .and(path("/flights"))
        .and(query_param("access_key", "test-key"))
        .and(query_param(param, value))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [flight] })))
}

/// Aviationstack record of flight `iata`/`icao` on `route` (IATA codes),
/// scheduled `(departure, estimated arrival)`, flown by `icao24`.
fn flight_record(
    (iata, icao): (&str, &str),
    route: (&str, &str),
    window: (&str, &str),
    icao24: Option<&str>,
) -> Value {
    json!({
        "flight": { "iata": iata, "icao": icao },
        "departure": { "iata": route.0, "scheduled": window.0 },
        "arrival": { "iata": route.1, "estimated": window.1 },
        "aircraft": { "icao24": icao24, "icao": "A320" }
    })
}

/// `flights.ron` as the tracker last saved it.
async fn persisted(bot: &TestBot) -> FlightTrackerState {
    let text = tokio::fs::read_to_string(bot.data_dir.path().join("flights.ron"))
        .await
        .unwrap();
    ron::from_str(&text).unwrap()
}

async fn persisted_flight(bot: &TestBot) -> TrackedFlight {
    persisted(bot)
        .await
        .flights
        .into_iter()
        .next()
        .expect("persisted flight")
}

/// The tracked flight, `None` when nothing was ever saved.
async fn tracked_flight(bot: &TestBot) -> Option<TrackedFlight> {
    if !bot.data_dir.path().join("flights.ron").exists() {
        return None;
    }
    persisted(bot).await.flights.into_iter().next()
}

async fn request_count(bot: &TestBot, p: &str) -> usize {
    bot.adsb_mock
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == p)
        .count()
}

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

#[tokio::test]
async fn track_command_enriches_flight_from_aviationstack_once() {
    let mut bot = aviationstack_bot().await;
    get("/hex/3C6589", adsb(&[cruising("3C6589", "DLH1234")]))
        .mount(&bot.adsb_mock)
        .await;
    let mut record = flight_record(
        ("LH1234", "DLH1234"),
        ("FRA", "MUC"),
        ("2026-04-18T09:45:00Z", "2026-04-18T11:00:00Z"),
        Some("3c6589"),
    );
    record["departure"]["actual_runway"] = json!("2026-04-18T10:05:00+00:00");
    aviationstack("flight_icao", "DLH1234", record)
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!track DLH1234").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("FRA") && ack.contains("MUC"), "got: {ack}");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(request_count(&bot, "/flights").await, 1);
    let flight = persisted_flight(&bot).await;
    assert_eq!(flight.takeoff_at, Some(ts("2026-04-18T10:05:00Z")));
    assert_eq!(
        flight.target_confirmation,
        TargetConfirmation::ConfirmedByCallsign
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn track_command_by_hex_promotes_observed_callsign_and_route() {
    let mut bot = TestBotBuilder::new().spawn().await;
    get("/hex/3C6589", adsb(&[cruising("3C6589", "DLH1234")]))
        .mount(&bot.adsb_mock)
        .await;
    get(
        "/callsign/DLH1234",
        json!({ "response": { "flightroute": {
            "origin": { "iata_code": "FRA", "icao_code": "EDDF" },
            "destination": { "iata_code": "MUC", "icao_code": "EDDM" }
        }}}),
    )
    .mount(&bot.adsb_mock)
    .await;

    bot.send("alice", "!track 3C6589").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(
        ack.contains("DLH1234") && ack.contains("EDDF→EDDM"),
        "got: {ack}"
    );

    let flight = persisted_flight(&bot).await;
    assert_eq!(flight.callsign.as_deref(), Some("DLH1234"));
    assert_eq!(flight.route, Some(("EDDF".to_string(), "EDDM".to_string())));
    assert!(
        flight.dest_lat.is_some(),
        "ICAO destination resolves coords"
    );
    assert_eq!(flight.hex_source, Some(HexSource::UserInput));
    assert_eq!(
        flight.target_confirmation,
        TargetConfirmation::InferredByAssignedHex
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn track_ack_appends_takeoff_and_does_not_say_adsb_visible() {
    let mut bot = TestBotBuilder::new().spawn().await;
    get(
        "/hex/3C6589",
        adsb(&[aircraft("3C6589", Some("DLH1234"), json!(800), 80.0, 1200)]),
    )
    .mount(&bot.adsb_mock)
    .await;

    bot.send("alice", "!track 3C6589").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(
        ack.contains(&format_msg::takeoff("")),
        "Takeoff must be on the ack: {ack}"
    );
    assert!(
        !ack.contains(&format_msg::adsb_visible("")),
        "AdsbVisible must be swallowed: {ack}"
    );
    bot.expect_silent(Duration::from_millis(400)).await;

    bot.shutdown().await;
}

#[tokio::test]
async fn aviationstack_resolved_future_flight_strict_chills_without_adsb_lookup() {
    let mut bot = aviationstack_bot().await;
    aviationstack(
        "flight_iata",
        "LH1929",
        flight_record(
            ("LH1929", "DLH1929"),
            ("BER", "MUC"),
            ("2026-04-18T16:00:00Z", "2026-04-18T17:10:00Z"),
            Some("3c6497"),
        ),
    )
    .mount(&bot.adsb_mock)
    .await;

    bot.send("alice", "!track LH1929").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("DLH1929"), "got: {ack}");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        request_count(&bot, "/hex/3C6497").await,
        0,
        "strict chill must not query ADS-B more than 3h before departure"
    );
    let flight = persisted_flight(&bot).await;
    assert_eq!(flight.hex.as_deref(), Some("3C6497"));
    assert_eq!(flight.hex_source, Some(HexSource::AviationStack));
    assert_eq!(flight.target_confirmation, TargetConfirmation::Pending);
    assert_eq!(flight.last_adsb_poll_at, None);

    bot.shutdown().await;
}

/// The same number flies every day: today's flight is on ADS-B when the
/// tracking starts, and only the record of the requested date may be used.
#[tokio::test]
async fn dated_flight_waits_for_its_day_and_pings_its_owner_at_arrival() {
    // From 14:00 to the next morning, so the 1337 tracker stays silent.
    let mut bot = TestBotBuilder::new()
        .at(ts("2026-04-19T12:00:00Z"))
        .with_config(enable_aviationstack)
        .with_settings(set_aviationstack_enabled)
        .spawn()
        .await;
    let record = |date: &str, landed: Option<&str>| {
        json!({
            "flight_date": date,
            "flight": { "iata": "LH1929", "icao": "DLH1929" },
            "departure": { "iata": "BER", "scheduled": format!("{date}T06:00:00Z") },
            "arrival": { "iata": "MUC", "actual": landed },
        })
    };
    Mock::given(method("GET"))
        .and(path("/flights"))
        .and(query_param("flight_iata", "LH1929"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [
            record("2026-04-19", Some("2026-04-19T07:10:00Z")),
            record("2026-04-20", None),
        ] })))
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!track LH1929 2026-04-20 ping").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    let date = "2026-04-20".parse().unwrap();
    assert!(ack.contains(&tracker_msg::awaiting_schedule(date)), "{ack}");
    assert_eq!(request_count(&bot, "/flights").await, 0);

    // The path also answered the route lookup of `!track`; from here on it
    // counts ADS-B lookups.
    let before = request_count(&bot, "/callsign/DLH1929").await;
    let on_adsb = |alt: Value, rate| {
        let mut near_munich = aircraft("3c6497", Some("DLH1929"), alt, 20.0, rate);
        near_munich["lat"] = json!(48.6);
        near_munich["lon"] = json!(11.8);
        adsb(&[near_munich])
    };
    get("/callsign/DLH1929", on_adsb(json!(12000), -1800))
        .mount(&bot.adsb_mock)
        .await;
    get("/hex/3C6497", on_adsb(json!("ground"), 0))
        .mount(&bot.adsb_mock)
        .await;

    bot.clock.set(ts("2026-04-19T20:00:00Z"));
    let deadline = tokio::time::Instant::now() + common::GENEROUS_WAIT;
    let scheduled = Some(ts("2026-04-20T06:00:00Z"));
    while persisted_flight(&bot).await.scheduled_departure_at != scheduled {
        assert!(tokio::time::Instant::now() < deadline, "no schedule");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(request_count(&bot, "/callsign/DLH1929").await, before);

    tokio::time::sleep(Duration::from_millis(50)).await;
    bot.clock.set(ts("2026-04-20T06:50:00Z"));
    let visible = bot.expect_say(Duration::from_secs(5)).await;
    assert!(!visible.contains("@alice"), "{visible}");
    let descent = bot.expect_say(Duration::from_secs(5)).await;
    assert!(
        descent.contains("@alice") && descent.contains(&format_msg::descent("")),
        "{descent}"
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    bot.clock.set(ts("2026-04-20T07:10:00Z"));
    let landed = bot.expect_say(Duration::from_secs(5)).await;
    assert!(landed.contains("@alice"), "{landed}");

    bot.shutdown().await;
}

#[tokio::test]
async fn track_per_user_cooldown_blocks_second_aviationstack_lookup() {
    let mut bot = aviationstack_bot().await;
    Mock::given(method("GET"))
        .and(path("/flights"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&bot.adsb_mock)
        .await;

    bot.send("mallory", "!track LH1931").await;
    bot.expect_say(Duration::from_secs(5)).await;
    let after_first = request_count(&bot, "/flights").await;
    assert!(after_first > 0, "the first !track queries Aviationstack");

    bot.send("mallory", "!track LH1932").await;
    let reply = bot.expect_say(Duration::from_secs(5)).await;
    assert!(reply.contains(reply_msg::COOLDOWN_PREFIX), "got: {reply}");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        request_count(&bot, "/flights").await,
        after_first,
        "!track on cooldown must not reach Aviationstack"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn aviationstack_codeshare_confirms_operating_callsign_alias() {
    let mut bot = aviationstack_bot().await;
    aviationstack(
        "flight_iata",
        "AF1234",
        flight_record(
            ("AF1234", "KLM1234"),
            ("CDG", "AMS"),
            ("2026-04-18T10:30:00Z", "2026-04-18T11:45:00Z"),
            Some("3c1234"),
        ),
    )
    .mount(&bot.adsb_mock)
    .await;
    get(
        "/hex/3C1234",
        adsb(&[aircraft(
            "3C1234",
            Some("AFR1234"),
            json!(12000),
            280.0,
            1200,
        )]),
    )
    .mount(&bot.adsb_mock)
    .await;
    // Callsigns are polled before the Aviationstack hex; none is airborne
    // under KLM1234/AF1234 (adsb.lol answers an unknown callsign with 200 + empty).
    Mock::given(method("GET"))
        .and(path_regex(r"^/callsign/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(adsb(&[])))
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!track AF1234").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("KLM1234"), "got: {ack}");

    let flight = persisted_flight(&bot).await;
    assert_eq!(flight.callsign.as_deref(), Some("KLM1234"));
    assert_eq!(
        flight.target_confirmation,
        TargetConfirmation::ConfirmedByCallsign
    );
    assert_eq!(flight.observed_callsign.as_deref(), Some("AFR1234"));
    for alias in ["AF1234", "AFR1234", "KLM1234"] {
        assert!(
            flight.alias_callsigns.iter().any(|a| a == alias),
            "{alias} missing from {:?}",
            flight.alias_callsigns
        );
    }

    bot.shutdown().await;
}

#[tokio::test]
async fn duplicate_tracking_rejects_existing_operating_alias() {
    let mut bot = TestBotBuilder::new()
        .with_config(enable_aviationstack)
        .with_settings(|o| {
            set_aviationstack_enabled(o);
            o.reply_emotes.invalid = Some(vec!["TestInvalid".into()]);
        })
        .spawn()
        .await;
    aviationstack(
        "flight_iata",
        "AF1234",
        flight_record(
            ("AF1234", "KLM1234"),
            ("CDG", "AMS"),
            ("2026-04-18T10:30:00Z", "2026-04-18T11:45:00Z"),
            None,
        ),
    )
    .mount(&bot.adsb_mock)
    .await;
    get("/callsign/KLM1234", adsb(&[]))
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!track AF1234").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("KLM1234"), "got: {ack}");

    bot.send("bob", "!track AFR1234").await;
    let duplicate = bot.expect_reply(Duration::from_secs(5)).await;
    assert_eq!(
        duplicate,
        format!("{} TestInvalid", tracker_msg::already_tracked("AFR1234"))
    );

    bot.shutdown().await;
}

/// A flight whose assigned hex stays visible (with a mismatched callsign, so it
/// sits in `AircraftVisible`) freezes `last_seen` because that anchor only moves
/// on direct target confirmation. A separate `last_visible_at` anchor must keep
/// the tracking-lost removal timer alive: a single transient empty ADS-B poll
/// must NOT instantly remove the flight, but a sustained absence past
/// `TRACKING_LOST_REMOVAL` still removes it and announces the loss.
#[tokio::test]
async fn visible_assigned_hex_then_one_empty_poll_keeps_flight_within_grace_window() {
    // Start well clear of 13:37 Berlin so the long clock advances below never
    // trip the 1337 reminder; 14:00Z is 16:00 Berlin in April (CEST).
    let mut bot = TestBotBuilder::new()
        .at(ts("2026-04-18T14:00:00Z"))
        .with_config(enable_aviationstack)
        .with_settings(set_aviationstack_enabled)
        .spawn()
        .await;
    aviationstack(
        "flight_icao",
        "DLH1929",
        flight_record(
            ("LH1929", "DLH1929"),
            ("BER", "MUC"),
            ("2026-04-18T12:00:00Z", "2026-04-18T13:10:00Z"),
            Some("3c6497"),
        ),
    )
    .mount(&bot.adsb_mock)
    .await;
    // Initial confirm: assigned hex with the matching callsign.
    get("/hex/3C6497", adsb(&[cruising("3C6497", "DLH1929")]))
        .up_to_n_times(1)
        .mount(&bot.adsb_mock)
        .await;
    // Long visible stretch: assigned hex still present but the callsign is now
    // mismatched, so the flight sits in AircraftVisible and `last_seen` freezes.
    get(
        "/hex/3C6497",
        adsb(&[aircraft(
            "3C6497",
            Some("DLH9999"),
            json!(12000),
            280.0,
            -1800,
        )]),
    )
    .up_to_n_times(5)
    .mount(&bot.adsb_mock)
    .await;
    // After the visible stretch, the aircraft disappears from ADS-B.
    get("/hex/3C6497", adsb(&[])).mount(&bot.adsb_mock).await;

    bot.send("alice", "!track DLH1929").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("DLH1929"), "got: {ack}");

    // Drive five visible polls, advancing 7 minutes each so the total stretch
    // (~35 min) pushes `last_seen` far past TRACKING_LOST_REMOVAL (1800s). With
    // `last_visible_at` driving the removal timer, the flight stays tracked.
    for _ in 0..5 {
        bot.clock.advance(SignedDuration::from_mins(7));
        bot.expect_silent(Duration::from_millis(200)).await;
    }
    assert_eq!(
        persisted_flight(&bot).await.target_confirmation,
        TargetConfirmation::AircraftVisible
    );

    // One transient empty poll. The flight must survive the grace window: it is
    // still tracked, still AircraftVisible, and no tracking-lost line was sent.
    bot.clock.advance(SignedDuration::from_mins(7));
    bot.expect_silent(Duration::from_millis(300)).await;
    assert_eq!(
        persisted_flight(&bot).await.target_confirmation,
        TargetConfirmation::AircraftVisible
    );

    // Keep returning empty past TRACKING_LOST_REMOVAL measured from the last
    // visible poll. The flight is removed and the loss is announced.
    // One long jump would look like an outage, which does not count.
    for _ in 0..4 {
        bot.clock.advance(SignedDuration::from_mins(5));
        bot.expect_silent(Duration::from_millis(200)).await;
    }
    bot.clock.advance(SignedDuration::from_mins(5));
    let lost = bot.expect_say(Duration::from_secs(5)).await;
    assert!(
        lost.contains(&format_msg::tracking_lost("")),
        "expected tracking-lost message, got: {lost}"
    );

    // The removal message is sent just before the state is persisted; poll until
    // the atomic save lands instead of guessing a flush delay (slow under coverage).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !persisted(&bot).await.flights.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "flight should be removed after sustained ADS-B absence"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    bot.shutdown().await;
}

/// The assigned hex seen without any callsign is inferred as the target only
/// inside the departure window (the bot clock is 11:00Z).
#[tokio::test]
async fn aviationstack_hex_without_adsb_callsign_is_inferred_only_in_departure_window() {
    for (window, ac, confirmation, hex_source) in [
        (
            ("2026-04-18T11:30:00Z", "2026-04-18T12:40:00Z"),
            aircraft("3C6497", None, json!("ground"), 0.0, 0),
            TargetConfirmation::InferredByAssignedHex,
            HexSource::Adsb,
        ),
        (
            ("2026-04-18T07:30:00Z", "2026-04-18T08:40:00Z"),
            aircraft("3C6497", None, json!(12000), 280.0, 0),
            TargetConfirmation::AircraftVisible,
            HexSource::AviationStack,
        ),
    ] {
        let mut bot = aviationstack_bot().await;
        aviationstack(
            "flight_icao",
            "DLH1929",
            flight_record(
                ("LH1929", "DLH1929"),
                ("BER", "MUC"),
                window,
                Some("3c6497"),
            ),
        )
        .mount(&bot.adsb_mock)
        .await;
        get("/hex/3C6497", adsb(&[ac])).mount(&bot.adsb_mock).await;

        bot.send("alice", "!track DLH1929").await;
        let ack = bot.expect_say(Duration::from_secs(5)).await;
        assert!(ack.contains("DLH1929"), "got: {ack}");

        let flight = persisted_flight(&bot).await;
        assert_eq!(flight.target_confirmation, confirmation, "{window:?}");
        assert_eq!(flight.observed_callsign, None);
        assert_eq!(flight.hex_source, Some(hex_source), "{window:?}");

        bot.shutdown().await;
    }
}

/// An Aviationstack miss falls back to ADS-B-only pending tracking, and a user
/// already holding such a pending-unknown flight cannot park a second one:
/// unknown callsigns would otherwise hold slots for 24 h each.
#[tokio::test]
async fn aviationstack_miss_tracks_adsb_only_and_caps_pending_unknown_per_user() {
    let mut bot = TestBotBuilder::new()
        .with_config(enable_aviationstack)
        .with_settings(|o| {
            set_aviationstack_enabled(o);
            o.cooldowns.track = Some(1);
            o.reply_emotes.limit = Some(vec!["TestLimit".into()]);
        })
        .spawn()
        .await;
    Mock::given(method("GET"))
        .and(path("/flights"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&bot.adsb_mock)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/callsign/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(adsb(&[])))
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!track DLH1234").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(
        ack.contains("DLH1234") && ack.contains(tracker_msg::AVIATIONSTACK_FALLBACK),
        "got: {ack}"
    );
    let flight = persisted_flight(&bot).await;
    assert_eq!(flight.hex, None);
    assert_eq!(flight.target_confirmation, TargetConfirmation::Pending);
    assert!(flight.last_adsb_poll_at.is_some());

    // Outlast the 1 s `!track` cooldown so the cap, not the cooldown, answers.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    bot.send("alice", "!track DLH5678").await;
    let rejection = bot.expect_reply(Duration::from_secs(5)).await;
    assert_eq!(
        rejection,
        format!("{} TestLimit", tracker_msg::pending_user_limit("DLH5678"))
    );
    assert_eq!(
        persisted(&bot).await.flights.len(),
        1,
        "only the first track is kept"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn track_command_keeps_pending_flight_with_stale_scheduled_departure() {
    let mut bot = aviationstack_bot().await;
    get("/hex/48C2A2", adsb(&[])).mount(&bot.adsb_mock).await;
    aviationstack(
        "flight_iata",
        "FR196",
        flight_record(
            ("FR196", "RYR196"),
            ("BER", "BUD"),
            ("2026-04-17T10:30:00Z", "2026-04-17T12:00:00Z"),
            Some("48c2a2"),
        ),
    )
    .mount(&bot.adsb_mock)
    .await;

    bot.send("alice", "!track FR196").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("RYR196"), "got: {ack}");
    bot.expect_silent(Duration::from_millis(200)).await;

    let flight = persisted_flight(&bot).await;
    assert_eq!(flight.hex.as_deref(), Some("48C2A2"));
    assert_eq!(
        flight.scheduled_departure_at,
        Some(ts("2026-04-17T10:30:00Z"))
    );
    assert_eq!(
        request_count(&bot, "/hex/48C2A2").await,
        1,
        "stale pending flight should not be repolled immediately"
    );

    bot.shutdown().await;
}

/// EI336, not yet on ADS-B when tracked.
async fn mount_ein336(bot: &TestBot) {
    aviationstack(
        "flight_icao",
        "EIN336",
        flight_record(
            ("EI336", "EIN336"),
            ("DUB", "BER"),
            ("2026-04-18T10:30:00Z", "2026-04-18T12:45:00Z"),
            None,
        ),
    )
    .mount(&bot.adsb_mock)
    .await;
}

#[tokio::test]
async fn pending_flight_polls_when_due_and_becomes_visible() {
    let mut bot = aviationstack_bot().await;
    mount_ein336(&bot).await;
    get("/callsign/EIN336", adsb(&[]))
        .up_to_n_times(1)
        .mount(&bot.adsb_mock)
        .await;
    get(
        "/callsign/EIN336",
        adsb(&[aircraft(
            "4ca123",
            Some("EIN336"),
            json!(12000),
            280.0,
            1200,
        )]),
    )
    .mount(&bot.adsb_mock)
    .await;

    bot.send("alice", "!track EIN336").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("EIN336"), "got: {ack}");

    tokio::time::sleep(Duration::from_millis(50)).await;
    bot.clock.advance(SignedDuration::from_mins(2));

    let visible = bot.expect_say(Duration::from_secs(5)).await;
    assert!(
        visible.contains("EIN336") && visible.contains(&format_msg::adsb_visible("")),
        "got: {visible}"
    );

    // Read with no grace sleep: the tracker saves before it announces, so the
    // state must already be on disk when the line arrives.
    let flight = persisted_flight(&bot).await;
    assert!(flight.last_seen.is_some());
    assert_eq!(flight.hex.as_deref(), Some("4CA123"));
    assert_eq!(flight.hex_source, Some(HexSource::Adsb));
    assert_eq!(
        flight.target_confirmation,
        TargetConfirmation::ConfirmedByCallsign
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        request_count(&bot, "/callsign/EIN336").await,
        2,
        "one lookup at !track, one when due; no immediate repoll"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn pending_flight_expires_without_extra_adsb_call() {
    let mut bot = aviationstack_bot().await;
    mount_ein336(&bot).await;
    get("/callsign/EIN336", adsb(&[]))
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!track EIN336").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("EIN336"), "got: {ack}");

    tokio::time::sleep(Duration::from_millis(50)).await;
    bot.clock.advance(SignedDuration::from_hours(13));

    let expired = bot.expect_say(Duration::from_secs(5)).await;
    assert!(
        expired.contains("EIN336") && expired.contains(&format_msg::pending_expired("")),
        "got: {expired}"
    );
    assert_eq!(request_count(&bot, "/callsign/EIN336").await, 1);

    let deadline = tokio::time::Instant::now() + common::GENEROUS_WAIT;
    while !persisted(&bot).await.flights.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "flight tracker did not clear expired flight in time"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    bot.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixtures seed files directly"
)]
async fn tracker_answers_dashboard_commands_while_polling() {
    twitch_1337::install_crypto_provider();
    let now = ts("2026-04-18T11:00:00Z");
    let data_dir = tempfile::TempDir::new().unwrap();
    let state = FlightTrackerState {
        flights: vec![TrackedFlight {
            target_confirmation: TargetConfirmation::ConfirmedByCallsign,
            phase: FlightPhase::Cruise,
            altitude_ft: Some(35_000),
            ground_speed_kts: Some(450.0),
            last_seen: Some(now),
            last_visible_at: Some(now),
            ..crate::pending_flight(now)
        }],
        flight_info_cache: Vec::new(),
        unsaved: false,
    };
    tokio::fs::write(
        data_dir.path().join("flights.ron"),
        ron::ser::to_string(&state).unwrap(),
    )
    .await
    .unwrap();

    let adsb_mock = wiremock::MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/callsign/DLH1234"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(1_500))
                .set_body_json(adsb(&[cruising("3C6589", "DLH1234")])),
        )
        .mount(&adsb_mock)
        .await;

    let _transport = fake_transport::install().await;
    let client_cfg = ClientConfig::new_simple(StaticLoginCredentials::new(
        "bot".to_owned(),
        Some("test-token".to_owned()),
    ));
    let (_incoming, client) = twitch_irc::TwitchIRCClient::<
        fake_transport::FakeTransport,
        StaticLoginCredentials,
    >::new(client_cfg);
    let client = std::sync::Arc::new(client);
    client.join("test_channel".to_string()).expect("join");
    let sender = ChatSender::new(client, None);
    let aviation = AviationClient::new_with_base_url(
        adsb_mock.uri(),
        adsb_mock.uri(),
        twitch_1337_outbound::client().build().unwrap(),
    );
    let clock = FakeClock::new(now);
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let lifecycle = Lifecycle::new();
    let tracker_task = tokio::spawn(run_flight_tracker(
        rx,
        sender,
        "test_channel".to_string(),
        aviation,
        SettingsHandle::from_settings(Settings::compiled_defaults()),
        data_dir.path().to_path_buf(),
        clock,
        lifecycle.clone(),
    ));

    tokio::time::sleep(Duration::from_millis(100)).await;

    let (snapshot_tx, snapshot_rx) = tokio::sync::oneshot::channel();
    tx.send(TrackerCommand::Snapshot { reply: snapshot_tx })
        .await
        .unwrap();
    let snapshot = tokio::time::timeout(Duration::from_millis(500), snapshot_rx)
        .await
        .expect("snapshot should not wait for ADS-B poll")
        .unwrap();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].identifier, "DLH1234");

    let (delete_tx, delete_rx) = tokio::sync::oneshot::channel();
    tx.send(TrackerCommand::DeleteFromWeb {
        identifier: "DLH1234".to_string(),
        reply: delete_tx,
    })
    .await
    .unwrap();
    let removed = tokio::time::timeout(Duration::from_millis(500), delete_rx)
        .await
        .expect("delete should not wait for ADS-B poll")
        .unwrap();
    assert_eq!(removed.as_deref(), Some("DLH1234"));

    // The sender is intentionally retained: shutdown must be driven by the
    // latched lifecycle, and the already-started provider request may finish.
    lifecycle.request_graceful_stop();
    tokio::time::timeout(Duration::from_secs(3), tracker_task)
        .await
        .expect("tracker should shut down")
        .unwrap()
        .unwrap();
}

/// `ZZ` is not in the baked airline table, so the lookup chain starts with a
/// five-second airline request. A stop must not wait for it.
#[tokio::test]
async fn shutdown_drops_a_stalled_track_lookup() {
    let bot = TestBotBuilder::new().spawn().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
        .mount(&bot.adsb_mock)
        .await;
    bot.send("alice", "!track ZZ123").await;
    while bot.adsb_mock.received_requests().await.unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The supervisor drains for five seconds.
    tokio::time::timeout(Duration::from_secs(4), bot.shutdown())
        .await
        .expect("a stalled lookup held up the shutdown");
}

/// Repro: `!track DE1513` (IATA, Condor) must find the aircraft that broadcasts
/// the resolved ICAO callsign `CFG1513` on ADS-B, exactly like `!track CFG1513`.
/// The number is never looked up as a hex, although it is a valid one.
#[tokio::test]
async fn track_iata_flight_number_resolves_to_icao_callsign_on_adsb() {
    let mut bot = TestBotBuilder::new().spawn().await;
    // Only the resolved ICAO callsign appears on ADS-B.
    get("/callsign/CFG1513", adsb(&[cruising("3c6589", "CFG1513")]))
        .with_priority(1)
        .mount(&bot.adsb_mock)
        .await;
    // A stranger whose hex reads like a flight number.
    get("/hex/AA1234", adsb(&[cruising("AA1234", "N76543")]))
        .with_priority(1)
        .mount(&bot.adsb_mock)
        .await;
    // Everything else is empty.
    Mock::given(method("GET"))
        .and(path_regex(r"^/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(adsb(&[])))
        .with_priority(10)
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!track DE1513").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    assert!(ack.contains("CFG1513"), "got: {ack}");

    let flight = persisted_flight(&bot).await;
    assert_eq!(flight.callsign.as_deref(), Some("CFG1513"));
    assert_eq!(
        flight.target_confirmation,
        TargetConfirmation::ConfirmedByCallsign
    );
    assert_eq!(request_count(&bot, "/hex/DE1513").await, 0);

    bot.send("bob", "!track AA1234").await;
    let reply = bot.expect_reply(Duration::from_secs(10)).await;
    assert!(
        reply.contains(&tracker_msg::not_found_in_adsb("AA1234")),
        "{reply}"
    );
    assert_eq!(request_count(&bot, "/hex/AA1234").await, 0);

    bot.shutdown().await;
}

/// ADS-B knows neither a hex nor a callsign, unless a mock with a higher
/// priority says otherwise.
async fn mount_empty_adsb(bot: &TestBot) {
    Mock::given(method("GET"))
        .and(path_regex("^/(hex|callsign)/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(adsb(&[])))
        .with_priority(10)
        .mount(&bot.adsb_mock)
        .await;
}

/// `A31234` is a hex and also Aegean 1234, which flies as `AEE1234`.
#[tokio::test]
async fn ambiguous_input_is_the_aircraft_only_while_adsb_sees_it() {
    let hex = || FlightIdentifier::Hex("A31234".to_owned());
    let flight = || FlightIdentifier::Callsign("A31234".to_owned());
    let failed = || tracker_msg::ADSB_FAILED.to_owned();
    for (hex_answer, in_reply, tracked, callsign_polls) in [
        (
            ResponseTemplate::new(200).set_body_json(adsb(&[cruising("A31234", "N76543")])),
            "N76543".to_owned(),
            Some(hex()),
            0,
        ),
        // One ADS-B lookup and one route lookup, which share the path.
        (
            ResponseTemplate::new(200).set_body_json(adsb(&[])),
            "AEE1234".to_owned(),
            Some(flight()),
            2,
        ),
        (ResponseTemplate::new(503), failed(), None, 0),
    ] {
        let mut bot = TestBotBuilder::new().spawn().await;
        mount_empty_adsb(&bot).await;
        Mock::given(path("/hex/A31234"))
            .respond_with(hex_answer)
            .mount(&bot.adsb_mock)
            .await;
        get("/callsign/AEE1234", adsb(&[cruising("4691C1", "AEE1234")]))
            .mount(&bot.adsb_mock)
            .await;

        bot.send("alice", "!track A31234").await;
        let reply = bot.expect_say(Duration::from_secs(10)).await;
        assert!(reply.contains(&in_reply), "{reply}");
        assert_eq!(request_count(&bot, "/hex/A31234").await, 1, "{reply}");
        assert_eq!(
            request_count(&bot, "/callsign/AEE1234").await,
            callsign_polls,
            "{reply}"
        );
        assert_eq!(tracked_flight(&bot).await.map(|f| f.identifier), tracked);

        bot.shutdown().await;
    }
}

/// Aviationstack also returns old records. One must not keep a flight that
/// ADS-B does not see.
#[tokio::test]
async fn ambiguous_input_waits_only_for_a_flight_that_is_not_over() {
    let record = |departure: &str, arrival: &str, status: &str, icao24: Option<&str>| {
        ResponseTemplate::new(200).set_body_json(json!({ "data": [{
            "flight_status": status,
            "flight": { "iata": "A31234", "icao": "AEE1234" },
            "departure": { "iata": "ATH", "scheduled": departure },
            "arrival": { "iata": "MUC", "scheduled": arrival },
            "aircraft": { "icao24": icao24 }
        }] }))
    };
    let yesterday = |icao24| {
        record(
            "2026-04-17T12:00:00Z",
            "2026-04-17T14:00:00Z",
            "scheduled",
            icao24,
        )
    };
    // The bot clock is 11:00Z on 2026-04-18.
    for (label, aviationstack, on_adsb, expected, lookups) in [
        (
            "departs in an hour",
            record(
                "2026-04-18T12:00:00Z",
                "2026-04-18T14:00:00Z",
                "scheduled",
                None,
            ),
            None,
            Some(TargetConfirmation::Pending),
            1,
        ),
        ("old record", yesterday(None), None, None, 1),
        (
            "old record, its aircraft flies as another flight",
            yesterday(Some("3c6497")),
            Some(("/hex/3C6497", cruising("3C6497", "DLH9999"))),
            None,
            1,
        ),
        (
            "old record, flight on ADS-B",
            yesterday(None),
            Some(("/callsign/AEE1234", cruising("4691C1", "AEE1234"))),
            Some(TargetConfirmation::ConfirmedByCallsign),
            1,
        ),
        (
            "cancelled, not polled yet",
            record(
                "2026-04-18T18:00:00Z",
                "2026-04-18T20:00:00Z",
                "cancelled",
                None,
            ),
            None,
            None,
            1,
        ),
        // Without a record both numbers are asked for.
        (
            "no record",
            ResponseTemplate::new(200).set_body_json(json!({ "data": [] })),
            None,
            None,
            2,
        ),
        ("over quota", ResponseTemplate::new(429), None, None, 2),
        ("outage", ResponseTemplate::new(503), None, None, 2),
    ] {
        let mut bot = aviationstack_bot().await;
        mount_empty_adsb(&bot).await;
        Mock::given(path("/flights"))
            .respond_with(aviationstack)
            .mount(&bot.adsb_mock)
            .await;
        if let Some((p, ac)) = on_adsb {
            get(p, adsb(&[ac])).mount(&bot.adsb_mock).await;
        }

        bot.send("alice", "!track A31234").await;
        let reply = bot.expect_say(Duration::from_secs(10)).await;
        let flight = tracked_flight(&bot).await;
        assert_eq!(
            flight.as_ref().map(|f| f.target_confirmation),
            expected,
            "{label}: {reply}"
        );
        match flight {
            Some(flight) => assert_eq!(flight.callsign.as_deref(), Some("AEE1234"), "{label}"),
            None => assert!(
                reply.contains(&tracker_msg::not_found_in_adsb("A31234")),
                "{label}: {reply}"
            ),
        }
        assert_eq!(request_count(&bot, "/flights").await, lookups, "{label}");
        // The answer is kept across a restart, also after a refusal.
        let cached = bot.data_dir.path().join("flights.ron").exists()
            && !persisted(&bot).await.flight_info_cache.is_empty();
        assert_eq!(cached, label != "outage", "{label}");

        bot.shutdown().await;
    }
}

/// A date only fits a flight number, so ADS-B is not asked about the hex.
#[tokio::test]
async fn ambiguous_input_with_a_date_is_the_flight() {
    let mut bot = aviationstack_bot().await;

    bot.send("alice", "!track A31234 2026-04-25").await;
    let ack = bot.expect_say(Duration::from_secs(5)).await;
    let date = "2026-04-25".parse().unwrap();
    assert!(ack.contains(&tracker_msg::awaiting_schedule(date)), "{ack}");
    assert_eq!(
        persisted_flight(&bot).await.callsign.as_deref(),
        Some("AEE1234")
    );
    assert_eq!(request_count(&bot, "/hex/A31234").await, 0);

    bot.shutdown().await;
}

/// Repro: when the raw `flight_iata=DE1513` query returns nothing or fails
/// transiently (5xx), enrichment must still try the resolved ICAO identity
/// (`flight_icao=CFG1513`): codeshare/marketing numbers often only resolve
/// under the operating ICAO callsign.
#[tokio::test]
async fn track_iata_flight_number_enriches_via_resolved_icao_query() {
    for primary in [
        ResponseTemplate::new(200).set_body_json(json!({ "data": [] })),
        ResponseTemplate::new(503),
    ] {
        let mut bot = aviationstack_bot().await;
        Mock::given(method("GET"))
            .and(path("/flights"))
            .and(query_param("flight_iata", "DE1513"))
            .respond_with(primary)
            .mount(&bot.adsb_mock)
            .await;
        aviationstack(
            "flight_icao",
            "CFG1513",
            json!({
                "flight": { "iata": "DE1513", "icao": "CFG1513" },
                "departure": { "iata": "FRA" },
                "arrival": { "iata": "PMI" },
                "aircraft": { "icao24": "3c6589", "icao": "A320" }
            }),
        )
        .mount(&bot.adsb_mock)
        .await;
        // The plane is live on ADS-B under CFG1513 (same aircraft via callsign or hex).
        let live = adsb(&[cruising("3c6589", "CFG1513")]);
        get("/callsign/CFG1513", live.clone())
            .mount(&bot.adsb_mock)
            .await;
        get("/hex/3C6589", live).mount(&bot.adsb_mock).await;

        bot.send("alice", "!track DE1513").await;
        let ack = bot.expect_say(Duration::from_secs(5)).await;
        assert!(ack.contains("FRA") && ack.contains("PMI"), "got: {ack}");

        bot.shutdown().await;
    }
}

/// Whatever name `!track` refuses as a duplicate, `!untrack` finds.
#[tokio::test]
async fn untrack_finds_the_flight_a_duplicate_track_was_refused_for() {
    let mut bot = aviationstack_bot().await;
    mount_empty_adsb(&bot).await;
    aviationstack(
        "flight_icao",
        "AEE1234",
        flight_record(
            ("A31234", "AEE1234"),
            ("ATH", "MUC"),
            ("2026-04-18T10:30:00Z", "2026-04-18T13:00:00Z"),
            Some("4691c1"),
        ),
    )
    .mount(&bot.adsb_mock)
    .await;
    // Another flight that the schedule puts on the same aircraft.
    aviationstack(
        "flight_iata",
        "LH1929",
        flight_record(
            ("LH1929", "DLH1929"),
            ("BER", "MUC"),
            ("2026-04-18T16:00:00Z", "2026-04-18T17:10:00Z"),
            Some("4691c1"),
        ),
    )
    .mount(&bot.adsb_mock)
    .await;
    // The assigned aircraft transmits another callsign.
    get("/hex/4691C1", adsb(&[cruising("4691C1", "DLH9999")]))
        .mount(&bot.adsb_mock)
        .await;
    bot.send_privmsg_as("alice", "1001", "!track AEE1234").await;
    bot.expect_say(Duration::from_secs(10)).await;

    let already = tracker_msg::already_tracked;
    let denied = || tracker_msg::UNTRACK_DENIED.to_owned();
    for (user, id, command, expected) in [
        ("bob", "2002", "!track DLH9999", already("DLH9999")),
        ("bob", "2002", "!untrack DLH9999", denied()),
        ("carol", "3003", "!track A31234", already("A31234")),
        ("carol", "3003", "!untrack A31234", denied()),
        ("dave", "4004", "!track LH1929", already("LH1929")),
        (
            "alice",
            "1001",
            "!untrack DLH9999",
            tracker_msg::untracked("AEE1234"),
        ),
    ] {
        bot.send_privmsg_as(user, id, command).await;
        let reply = bot.expect_say(Duration::from_secs(5)).await;
        assert!(reply.contains(&expected), "{command}: {reply}");
    }
    assert_eq!(request_count(&bot, "/hex/A31234").await, 0);
    assert!(persisted(&bot).await.flights.is_empty());

    bot.shutdown().await;
}

#[tokio::test]
async fn untrack_follows_owner_id_across_rename() {
    let mut bot = TestBotBuilder::new().spawn().await;
    get("/hex/3C6589", adsb(&[cruising("3C6589", "DLH1234")]))
        .mount(&bot.adsb_mock)
        .await;

    bot.send_privmsg_as("alice", "1001", "!track 3C6589").await;
    bot.expect_say(Duration::from_secs(5)).await;
    assert_eq!(persisted_flight(&bot).await.tracked_by_id, "1001");

    // Someone else now holds the old login.
    bot.send_privmsg_as("alice", "2002", "!untrack DLH1234")
        .await;
    let denied = bot.expect_say(Duration::from_secs(5)).await;
    assert!(denied.contains(tracker_msg::UNTRACK_DENIED), "{denied}");

    // The owner, renamed.
    bot.send_privmsg_as("alice_renamed", "1001", "!untrack DLH1234")
        .await;
    let ok = bot.expect_say(Duration::from_secs(5)).await;
    assert!(!ok.contains(tracker_msg::UNTRACK_DENIED), "{ok}");
    assert!(persisted(&bot).await.flights.is_empty());

    bot.shutdown().await;
}

#[tokio::test]
async fn hidden_admin_can_untrack_another_users_flight() {
    // `send` carries user-id 67890 and no badges.
    let mut bot = TestBotBuilder::new()
        .with_settings(|o| {
            o.twitch.hidden_admins = Some(vec!["67890".into()]);
        })
        .spawn()
        .await;
    get("/hex/3C6589", adsb(&[cruising("3C6589", "DLH1234")]))
        .mount(&bot.adsb_mock)
        .await;

    bot.send_privmsg_as("alice", "1001", "!track 3C6589").await;
    bot.expect_say(Duration::from_secs(5)).await;

    bot.send("sneaky", "!untrack DLH1234").await;
    let ok = bot.expect_say(Duration::from_secs(5)).await;
    assert!(!ok.contains(tracker_msg::UNTRACK_DENIED), "{ok}");
    assert!(persisted(&bot).await.flights.is_empty());

    bot.shutdown().await;
}
