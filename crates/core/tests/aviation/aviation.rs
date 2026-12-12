use super::common;

use std::time::Duration;

use common::TestBotBuilder;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, ResponseTemplate};

/// `!up` lists the aircraft above a postcode nearest first, each named by its
/// callsign, else registration, else hex, with an adsbdb route when known.
#[tokio::test]
async fn up_command_names_sorts_and_routes_aircraft_above_plz() {
    let mut bot = TestBotBuilder::new().spawn().await;

    // All inside the cone above 10115 (lat 52.5208, lon 13.4094); FAR1 sits
    // ~9 NM away, the others right above the point.
    Mock::given(method("GET"))
        .and(path_regex(r"^/point/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ac": [
                { "hex": "111111", "flight": "FAR1", "t": "A320", "alt_baro": 35000,
                  "lat": 52.5208, "lon": 13.5594, "gs": 450.0 },
                { "hex": "222222", "flight": "NEAR1", "r": "D-AIAA", "t": "A320",
                  "alt_baro": 35000, "lat": 52.5208, "lon": 13.4094, "gs": 450.0 },
                { "hex": "333333", "r": "D-EABC", "t": "C172", "alt_baro": 3500,
                  "lat": 52.52, "lon": 13.40, "gs": 110.0 },
                { "hex": "abcdef", "alt_baro": 2500, "lat": 52.52, "lon": 13.40, "gs": 90.0 }
            ],
            "ctime": 0,
            "now": 0,
            "total": 4
        })))
        .mount(&bot.adsb_mock)
        .await;
    // adsbdb knows only NEAR1's route.
    Mock::given(method("GET"))
        .and(path("/callsign/NEAR1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": { "flightroute": {
                "origin": { "iata_code": "FRA", "icao_code": "EDDF" },
                "destination": { "iata_code": "TXL" }
            }}
        })))
        .with_priority(1)
        .mount(&bot.adsb_mock)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/callsign/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "response": "unknown callsign" })),
        )
        .mount(&bot.adsb_mock)
        .await;

    bot.send("alice", "!up 10115").await;
    let out = bot.expect_say(Duration::from_secs(5)).await;
    // ICAO preferred; IATA when adsbdb has no ICAO.
    for shown in ["NEAR1", "EDDF→TXL", "D-EABC", "C172", "abcdef"] {
        assert!(out.contains(shown), "expected {shown} in: {out}");
    }
    for hidden in ["D-AIAA", "333333"] {
        assert!(
            !out.contains(hidden),
            "a better identifier wins over {hidden}: {out}"
        );
    }
    assert_eq!(out.matches('→').count(), 1, "only NEAR1 has a route: {out}");
    let near = out.find("NEAR1").unwrap();
    let far = out.find("FAR1").expect("FAR1 in output");
    assert!(near < far, "expected distance-sorted output: {out}");

    bot.shutdown().await;
}
