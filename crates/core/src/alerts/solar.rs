//! NOAA SWPC GOES X-ray flare feed. A flare is a whole-sun event, so the
//! only filter is class — there is no region.

use jiff::Timestamp;
use serde::Deserialize;

use super::Candidate;
use crate::settings::alerts::class_rank;

pub const DEFAULT_URL: &str =
    "https://services.swpc.noaa.gov/json/goes/primary/xray-flares-7-day.json";

/// Body cap. The 7-day flare list runs ~30 KiB live and stays well under
/// 1 MiB even in a storm week; 2 MiB is headroom on top.
pub(crate) const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct Flare {
    #[serde(default)]
    begin_time: Option<String>,
    #[serde(default)]
    max_time: Option<String>,
    #[serde(default)]
    max_class: Option<String>,
    #[serde(default)]
    satellite: Option<u32>,
}

/// Parse a feed body, keeping only flares at or above `min`. A body that
/// does not parse at all is an error; the handler logs and skips this
/// tick. This feed has no id field, so the dedupe key is begin_time +
/// satellite, which is unique per flare per spacecraft.
pub(crate) fn parse(body: &str, min: (u8, f64)) -> Result<Vec<Candidate>, serde_json::Error> {
    let flares = serde_json::from_str::<Vec<Flare>>(body)?;
    Ok(flares
        .into_iter()
        .filter_map(|f| {
            let class = f.max_class?;
            if class_rank(&class)? < min {
                return None;
            }
            let begin = f.begin_time?;
            let sat = f.satellite?;
            let at = f.max_time.as_deref()?.parse::<Timestamp>().ok()?;
            Some(Candidate {
                id: format!("{begin}-{sat}"),
                at,
                line: format!(
                    "🌞 Sonneneruption der Klasse {}, Maximum um {} Uhr, gemessen von GOES-{}",
                    class,
                    crate::util::to_berlin(at).strftime("%H:%M"),
                    sat
                ),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("fixtures/swpc.json");

    #[test]
    fn threshold_filters_below_min_class() {
        let m = class_rank("M").expect("M is valid");
        let out = parse(FIXTURE, m).expect("fixture is valid SWPC JSON");
        assert_eq!(out.len(), 2, "the C-class flare must be filtered out");
        assert_eq!(out[0].id, "2026-08-19T13:27:00Z-18");
        // 14:07 UTC in August is 16:07 Berlin (CEST, UTC+2)
        for (flare, class, time, satellite) in [
            (&out[0], "M2.1", "16:07", "GOES-18"),
            (&out[1], "X1.8", "17:07", "GOES-19"),
        ] {
            assert!(flare.line.contains(class));
            assert!(flare.line.contains(time));
            assert!(flare.line.contains(satellite));
        }
    }

    #[test]
    fn numeric_threshold_filters_inside_class() {
        let m6 = class_rank("M6").expect("M6 is valid");
        let out = parse(FIXTURE, m6).expect("fixture is valid SWPC JSON");
        // Fixture has M2.1 and X1.8; only X survives an M6 cutoff.
        assert_eq!(out.len(), 1);
        assert!(out[0].line.contains("X1.8"));
    }
}
