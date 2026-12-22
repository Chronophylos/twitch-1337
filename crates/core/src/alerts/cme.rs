//! CCMC DONKI WSA-ENLIL+Cone. Earth-directed means a parseable
//! `estimatedShockArrivalTime`. Glancing/minor only change the verb.
//! `impactList` is spacecraft — do not filter on it.
//!
//! DONKI runs most CMEs twice, out to 2.0 AU and then 5.5 AU, as separate
//! simulations minutes to hours apart. Dedupe is therefore on the modelled
//! CMEs, not the simulation.

use jiff::{Timestamp, civil, tz::Offset};
use serde::Deserialize;

use super::Candidate;

pub const DEFAULT_URL: &str = "https://ccmc.gsfc.nasa.gov/DONKI-API/get/WSAEnlilSimulations";

/// Body cap. DONKI's default window returns ~20 KiB live; each simulation
/// carries nested `cmeInputs`/`impactList`, so a busy month can grow it a lot.
/// 4 MiB leaves room for that without letting a bad upstream run away.
pub(crate) const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct Sim {
    #[serde(rename = "simulationID", default)]
    simulation_id: Option<String>,
    #[serde(rename = "estimatedShockArrivalTime", default)]
    estimated_shock_arrival_time: Option<String>,
    #[serde(rename = "isEarthGB", default)]
    is_earth_gb: bool,
    #[serde(rename = "isEarthMinorImpact", default)]
    is_earth_minor_impact: bool,
    #[serde(rename = "cmeInputs", default)]
    cme_inputs: Vec<CmeInput>,
}

#[derive(Debug, Deserialize)]
struct CmeInput {
    #[serde(rename = "CMEID", default)]
    cme_id: Option<String>,
    #[serde(default)]
    speed: Option<f64>,
    #[serde(rename = "isMostAccurate", default)]
    is_most_accurate: bool,
}

pub(crate) fn parse(body: &str) -> Result<Vec<Candidate>, serde_json::Error> {
    let sims = serde_json::from_str::<Vec<Sim>>(body)?;
    Ok(sims.into_iter().filter_map(candidate_from_sim).collect())
}

fn candidate_from_sim(sim: Sim) -> Option<Candidate> {
    let raw_id = sim.simulation_id.filter(|s| !s.is_empty())?;
    let at = parse_arrival(sim.estimated_shock_arrival_time.as_deref()?)?;
    let speed = pick_speed(&sim.cme_inputs);
    Some(Candidate {
        id: cme_set_id(&sim.cme_inputs).unwrap_or_else(|| strip_sim_version(&raw_id).to_owned()),
        at,
        line: format_line(sim.is_earth_gb, sim.is_earth_minor_impact, at, speed),
    })
}

/// The modelled CMEs' ids, sorted and joined. `None` when any is missing.
fn cme_set_id(inputs: &[CmeInput]) -> Option<String> {
    let mut ids = inputs
        .iter()
        .map(|i| i.cme_id.as_deref().filter(|id| !id.is_empty()))
        .collect::<Option<Vec<_>>>()?;
    ids.sort_unstable();
    (!ids.is_empty()).then(|| ids.join("+"))
}

/// Strip `/<digits>` only when the remainder still contains `/`.
fn strip_sim_version(id: &str) -> &str {
    match id.rsplit_once('/') {
        Some((head, ver))
            if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) && head.contains('/') =>
        {
            head
        }
        _ => id,
    }
}

fn parse_arrival(s: &str) -> Option<Timestamp> {
    let s = s.trim();
    if let Ok(ts) = s.parse::<Timestamp>() {
        return Some(ts);
    }
    let stripped = s.trim_suffix('Z');
    civil::DateTime::strptime("%Y-%m-%dT%H:%M", stripped)
        .or_else(|_| civil::DateTime::strptime("%Y-%m-%dT%H:%M:%S", stripped))
        .ok()
        .and_then(|n| Offset::UTC.to_timestamp(n).ok())
}

fn pick_speed(inputs: &[CmeInput]) -> Option<u64> {
    let chosen = inputs
        .iter()
        .find(|i| i.is_most_accurate)
        .or(inputs.first())?;
    let speed = chosen.speed?;
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    Some(speed.round() as u64)
}

fn format_line(glancing: bool, minor: bool, at: Timestamp, speed: Option<u64>) -> String {
    let verb = if glancing {
        "streift die Erde"
    } else if minor {
        "trifft die Erde schwach"
    } else {
        "trifft die Erde"
    };
    // The arrival is a forecast, often days out, so the day is part of it.
    let berlin = crate::util::to_berlin(at);
    let when = format!(
        "{}, {} um {}",
        super::weekday_de(berlin.weekday()),
        berlin.strftime("%d.%m."),
        berlin.strftime("%H:%M"),
    );
    match speed {
        Some(kms) => format!("☄️ Koronaler Massenauswurf {verb} ca. {when} Uhr, {kms} km/s"),
        None => format!("☄️ Koronaler Massenauswurf {verb} ca. {when} Uhr"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("fixtures/donki-enlil.json");

    #[test]
    fn keeps_only_parseable_arrival() {
        let out = parse(FIXTURE).expect("fixture is valid DONKI JSON");
        let ids: Vec<&str> = out.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "WSA-ENLIL/48223",
                "WSA-ENLIL/48223",
                "WSA-ENLIL/47918",
                "WSA-ENLIL/48303",
                "WSA-ENLIL/48001",
                "WSA-ENLIL/48026",
            ]
        );
        assert!(
            !ids.contains(&"WSA-ENLIL/47000"),
            "null arrival must drop even when isEarthGB is true"
        );
        assert!(
            !ids.contains(&"WSA-ENLIL/unversioned"),
            "unparseable arrival must drop"
        );
    }

    #[test]
    fn version_strip_collides_reruns_and_keeps_unversioned_shape() {
        let out = parse(FIXTURE).unwrap();
        assert_eq!(
            out[0].id, out[1].id,
            "/1 and /2 of the same case share an id"
        );
        assert_eq!(strip_sim_version("WSA-ENLIL/48223"), "WSA-ENLIL/48223");
        assert_eq!(strip_sim_version("WSA-ENLIL/48223/1"), "WSA-ENLIL/48223");
    }

    #[test]
    fn verb_matrix_and_speed() {
        let out = parse(FIXTURE).unwrap();
        // 06:00Z on Friday 2026-08-28 is 08:00 Berlin (CEST)
        assert_eq!(
            out[0].line,
            "☄️ Koronaler Massenauswurf trifft die Erde ca. Freitag, 28.08. um 08:00 Uhr, 650 km/s"
        );
        assert_eq!(
            out[2].line,
            "☄️ Koronaler Massenauswurf streift die Erde ca. Dienstag, 04.08. um 10:00 Uhr, 406 km/s"
        );
        assert_eq!(
            out[3].line,
            "☄️ Koronaler Massenauswurf trifft die Erde schwach ca. Sonntag, 30.08. um 09:00 Uhr, 500 km/s"
        );
        assert_eq!(
            out[4].line,
            "☄️ Koronaler Massenauswurf streift die Erde ca. Donnerstag, 20.08. um 14:00 Uhr, 300 km/s"
        );
        // RFC 3339 with seconds, no speed → no comma clause. 12:56Z → 14:56 Berlin
        assert_eq!(
            out[5].line,
            "☄️ Koronaler Massenauswurf trifft die Erde ca. Dienstag, 11.08. um 14:56 Uhr"
        );
    }

    #[test]
    fn arrival_after_berlin_midnight_shows_the_berlin_day() {
        // 23:30Z on Thursday is 01:30 Friday in Berlin (CEST).
        let at = "2026-08-27T23:30:00Z".parse().unwrap();
        assert_eq!(
            format_line(false, false, at, None),
            "☄️ Koronaler Massenauswurf trifft die Erde ca. Freitag, 28.08. um 01:30 Uhr"
        );
    }

    #[test]
    fn second_run_of_the_same_cmes_is_not_announced_again() {
        let run = |sim: u32, cmes: &[&str]| {
            let inputs: Vec<_> = cmes
                .iter()
                .map(|id| serde_json::json!({"CMEID": id, "speed": 385.0}))
                .collect();
            let body = serde_json::json!([{
                "simulationID": format!("WSA-ENLIL/{sim}/1"),
                "estimatedShockArrivalTime": "2026-12-25T12:00Z",
                "cmeInputs": inputs,
            }]);
            parse(&body.to_string()).unwrap()
        };
        let (a, b) = ("2026-12-21T16:24:00-CME-001", "2026-12-21T18:00:00-CME-001");
        let mut seen = std::collections::VecDeque::new();
        let mut announced = |candidates| {
            crate::alerts::select_announcements(
                candidates,
                &mut seen,
                "2026-12-21T20:00:00Z".parse().unwrap(),
                jiff::SignedDuration::from_hours(2),
            )
            .0
            .len()
        };
        assert_eq!(announced(run(50102, &[a])), 1);
        assert_eq!(announced(run(50103, &[a])), 0, "5.5 AU rerun");
        assert_eq!(announced(run(50104, &[a, b])), 1, "another CME joined");
        assert_eq!(announced(run(50105, &[b, a])), 0, "input order is noise");
    }
}
