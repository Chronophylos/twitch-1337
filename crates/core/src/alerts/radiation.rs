//! Gamma dose-rate (ODL) alerts from two keyless WFS feeds: BfS ODL-Info
//! (Germany, ~1,600 active probes) and PAA (Poland, 64 PMS stations).
//!
//! A station at or above `alerts.radiation.threshold_nsv` is a candidate,
//! deduped per station per Berlin day. Background is ~0.05–0.2 µSv/h and
//! rain washout roughly doubles it, so the 0.5 µSv/h default sits well
//! clear of weather. All new exceedances of one poll collapse into one
//! chat line per source, so a nationwide event is one line, not hundreds.
//!
//! BfS keeps only `site_status == 1` and ignores `validated`: during an
//! incident the freshest values may be unvalidated, and those are the ones
//! that matter. PAA is read from the `_eksport` layer with a CQL time
//! filter, keeping each station's newest hour; the `_mapa` layer the PAA
//! portal uses takes 45–80 s to answer, past the alerts request timeout.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use super::Candidate;

pub mod msg {
    /// One new station over the threshold. `reading` is a candidate line.
    pub fn single(reading: &str, source: &str) -> String {
        format!("☢️ Erhöhte Strahlung: {reading} ({source}, Hintergrund ca. 0,1 µSv/h)")
    }

    /// Several new stations; `peak` is the highest one's candidate line.
    pub fn summary(stations: usize, threshold_nsv: u32, peak: &str, source: &str) -> String {
        format!(
            "☢️ {stations} Stationen melden ≥ {:.2} µSv/h, Höchstwert: {peak} \
             ({source}, Hintergrund ca. 0,1 µSv/h)",
            f64::from(threshold_nsv) / 1000.0
        )
    }
}

pub const BFS_URL: &str = "https://www.imis.bfs.de/ogc/opendata/ows?service=WFS&version=1.1.0\
     &request=GetFeature&typeName=opendata:odlinfo_odl_1h_latest&outputFormat=application/json";

const PAA_BASE_URL: &str = "https://monitoring.paa.gov.pl/geoserver/ows?service=WFS&version=1.1.0\
     &request=GetFeature&typeName=paa:kcad_siec_pms_moc_dawki_eksport&outputFormat=application/json";

/// PAA history window. PAA publishes about an hour late; three hours always
/// holds each station's newest value without pulling the 30 MB history.
const PAA_WINDOW: SignedDuration = SignedDuration::from_hours(3);

/// Body caps. BfS runs ~0.9 MiB live, PAA's window ~32 KiB.
pub(crate) const BFS_MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const PAA_MAX_BODY_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Deserialize)]
struct FeatureCollection<P> {
    features: Vec<Feature<P>>,
}

#[derive(Debug, Deserialize)]
struct Feature<P> {
    properties: P,
}

#[derive(Debug, Deserialize)]
struct BfsProps {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    site_status: Option<u8>,
    #[serde(default)]
    end_measure: Option<String>,
    #[serde(default)]
    value: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct PaaProps {
    #[serde(default)]
    stacja: Option<String>,
    #[serde(default)]
    d_kon_pom: Option<String>,
    #[serde(default)]
    moc_dawki: Option<f64>,
}

/// One station's latest hourly dose rate. `key` is the dedupe id stem.
struct Reading {
    key: String,
    name: String,
    at: Timestamp,
    usv: f64,
}

pub(crate) fn paa_url(now: Timestamp) -> String {
    let since = (now - PAA_WINDOW).strftime("%Y-%m-%dT%H:%M:%SZ");
    // CQL_FILTER=d_kon_pom >= '<since>'
    format!("{PAA_BASE_URL}&CQL_FILTER=d_kon_pom%20%3E%3D%20%27{since}%27")
}

/// Parse the BfS latest-hour layer. Records missing a field are skipped; a
/// body that is not a feature collection is an error.
pub(crate) fn parse_bfs(
    body: &str,
    threshold_nsv: u32,
) -> Result<Vec<Candidate>, serde_json::Error> {
    let fc: FeatureCollection<BfsProps> = serde_json::from_str(body)?;
    let readings = fc.features.into_iter().filter_map(|f| {
        let p = f.properties;
        if p.site_status? != 1 {
            return None;
        }
        Some(Reading {
            key: p.id?,
            name: p.name?,
            at: p.end_measure?.parse().ok()?,
            usv: p.value?,
        })
    });
    Ok(candidates(readings, threshold_nsv))
}

/// Parse the PAA window. It holds several hours per station; only the
/// newest counts, so an hour that already dropped back is not announced.
pub(crate) fn parse_paa(
    body: &str,
    threshold_nsv: u32,
) -> Result<Vec<Candidate>, serde_json::Error> {
    let fc: FeatureCollection<PaaProps> = serde_json::from_str(body)?;
    let mut newest: HashMap<String, Reading> = HashMap::new();
    for p in fc.features.into_iter().map(|f| f.properties) {
        let (Some(name), Some(at), Some(usv)) = (
            p.stacja,
            p.d_kon_pom.and_then(|s| s.parse::<Timestamp>().ok()),
            p.moc_dawki,
        ) else {
            continue;
        };
        let reading = Reading {
            key: name.clone(),
            name,
            at,
            usv,
        };
        match newest.entry(reading.key.clone()) {
            Entry::Vacant(e) => {
                e.insert(reading);
            }
            Entry::Occupied(mut e) if e.get().at < at => {
                e.insert(reading);
            }
            Entry::Occupied(_) => {}
        }
    }
    Ok(candidates(newest.into_values(), threshold_nsv))
}

/// Readings at or above the threshold, highest first, so the first fresh
/// one after dedupe is the peak. `line` is the reading fragment that
/// [`collapse`] wraps into the chat line.
fn candidates(readings: impl IntoIterator<Item = Reading>, threshold_nsv: u32) -> Vec<Candidate> {
    let threshold = f64::from(threshold_nsv) / 1000.0;
    let mut hits: Vec<Reading> = readings
        .into_iter()
        .filter(|r| r.usv >= threshold)
        .collect();
    hits.sort_by(|a, b| b.usv.total_cmp(&a.usv));
    hits.into_iter()
        .map(|r| {
            let local = crate::util::to_berlin(r.at);
            Candidate {
                id: format!("{}:{}", r.key, local.date()),
                at: r.at,
                line: format!(
                    "{:.2} µSv/h in {} um {} Uhr",
                    r.usv,
                    r.name,
                    local.strftime("%H:%M")
                ),
            }
        })
        .collect()
}

/// Fold one poll's announced fragments (peak first) into one chat line.
pub(crate) fn collapse(fragments: Vec<String>, threshold_nsv: u32, source: &str) -> Vec<String> {
    match fragments.as_slice() {
        [] => fragments,
        [one] => vec![msg::single(one, source)],
        [peak, ..] => vec![msg::summary(fragments.len(), threshold_nsv, peak, source)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BFS: &str = include_str!("fixtures/bfs-odl.json");
    const PAA: &str = include_str!("fixtures/paa-eksport.json");

    fn ids(c: &[Candidate]) -> Vec<&str> {
        c.iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn bfs_keeps_operating_stations_over_threshold_peak_first() {
        let out = parse_bfs(BFS, 500).expect("fixture parses");
        // Below threshold, test-mode, and broken probes drop out; an
        // unvalidated reading (Ludwigslust) still counts.
        assert_eq!(ids(&out), ["DEZ1001:2026-12-04", "DEZ3232:2026-12-04"]);
        // 15:00 UTC in December is 16:00 Berlin (CET, UTC+1).
        assert_eq!(out[0].line, "1.84 µSv/h in Stuttgart um 16:00 Uhr");
    }

    #[test]
    fn paa_uses_each_stations_newest_hour_and_threshold_is_inclusive() {
        let out = parse_paa(PAA, 500).expect("fixture parses");
        // Włodawa was high an hour ago but is back to normal: not announced.
        // Toruń sits exactly on the threshold; Warszawa just below it.
        assert_eq!(ids(&out), ["Toruń:2026-12-04"]);
    }

    #[test]
    fn dedupe_id_rolls_over_at_berlin_midnight_not_utc() {
        // 23:30 UTC on Dec 4 is already Dec 5 in Berlin.
        let body = r#"{"features":[{"properties":{"stacja":"X",
            "d_kon_pom":"2026-12-04T23:30:00Z","moc_dawki":1.0}}]}"#;
        assert_eq!(ids(&parse_paa(body, 500).unwrap()), ["X:2026-12-05"]);
    }

    #[test]
    fn non_feature_collection_is_an_error_not_zero_stations() {
        for body in ["<html>", "{}", r#"{"status":"error"}"#] {
            assert!(parse_bfs(body, 500).is_err(), "{body}");
            assert!(parse_paa(body, 500).is_err(), "{body}");
        }
    }

    #[test]
    fn collapse_makes_one_line_per_poll() {
        assert!(collapse(Vec::new(), 500, "BfS").is_empty());
        assert_eq!(
            collapse(vec!["a".into()], 500, "BfS"),
            [msg::single("a", "BfS")]
        );
        assert_eq!(
            collapse(vec!["peak".into(), "b".into(), "c".into()], 500, "PAA"),
            [msg::summary(3, 500, "peak", "PAA")]
        );
    }

    #[test]
    fn paa_url_filters_the_last_three_hours() {
        let now: Timestamp = "2026-12-04T17:00:00Z".parse().unwrap();
        assert!(
            paa_url(now).ends_with("&CQL_FILTER=d_kon_pom%20%3E%3D%20%272026-12-04T14:00:00Z%27"),
            "{}",
            paa_url(now)
        );
    }
}
