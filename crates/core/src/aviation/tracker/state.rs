use std::path::Path;

use eyre::WrapErr as _;
use tokio::fs;
use tracing::info;

use super::{FlightIdentifier, FlightTrackerState, HexSource, TargetConfirmation};
use crate::aviation::tracker::metadata::seed_flight_aliases;
use crate::twitch::helix_users::UserLookup;
use crate::user_ids;

const FLIGHTS_FILENAME: &str = "flights.ron";

pub(crate) fn clear_pending_callsign_hexes(state: &mut FlightTrackerState) -> usize {
    let mut cleared = 0;
    for flight in &mut state.flights {
        if matches!(&flight.identifier, FlightIdentifier::Callsign(_))
            && flight.last_seen.is_none()
            && flight.hex.is_some()
            && flight.hex_source != Some(HexSource::AviationStack)
        {
            flight.hex = None;
            flight.hex_source = None;
            cleared += 1;
        }
    }
    cleared
}

fn migrate_target_confirmations(state: &mut FlightTrackerState) -> usize {
    let mut migrated = 0;
    for flight in &mut state.flights {
        if flight.target_confirmation == TargetConfirmation::Pending && flight.last_seen.is_some() {
            flight.target_confirmation = match flight.identifier {
                FlightIdentifier::Hex(_) => TargetConfirmation::InferredByAssignedHex,
                FlightIdentifier::Callsign(_) => TargetConfirmation::ConfirmedByCallsign,
            };
            migrated += 1;
        }
    }
    migrated
}

fn seed_missing_aliases(state: &mut FlightTrackerState) {
    for flight in &mut state.flights {
        seed_flight_aliases(flight);
    }
}

/// Seed `last_visible_at` (the tracking-lost removal anchor) for flights
/// persisted before the field existed. Prefer the freshest ADS-B poll timestamp
/// when present so restored `AircraftVisible` flights do not collapse the grace
/// window back to a stale target-confirmed `last_seen`. Returns how many flights
/// were backfilled.
fn backfill_visible_anchor(state: &mut FlightTrackerState) -> usize {
    let mut backfilled = 0;
    for flight in &mut state.flights {
        if flight.last_visible_at.is_none()
            && let Some(last_seen) = flight.last_seen
        {
            flight.last_visible_at = Some(
                flight
                    .last_adsb_poll_at
                    .map_or(last_seen, |last_poll| last_poll.max(last_seen)),
            );
            backfilled += 1;
        }
    }
    backfilled
}

// MIGRATION(user-ids): fill `tracked_by_id` from the owner login, dropping flights
// whose owner Helix does not know — remove when every production store has been
// loaded once in the id format
async fn migrate_owner_ids(
    state: &mut FlightTrackerState,
    users: &dyn UserLookup,
) -> eyre::Result<()> {
    // Collected: a closure-adapter iterator held across `.await` breaks `Send`.
    let legacy: Vec<&str> = state
        .flights
        .iter()
        .filter(|f| f.tracked_by_id.is_empty())
        .map(|f| f.tracked_by.as_str())
        .collect();
    let ids = user_ids::resolve_logins(users, "flights", legacy).await?;
    state.flights.retain_mut(|f| {
        if !f.tracked_by_id.is_empty() {
            return true;
        }
        let Some(id) = ids.get(&f.tracked_by.to_ascii_lowercase()) else {
            return false;
        };
        f.tracked_by_id.clone_from(id);
        true
    });
    Ok(())
}

/// Loads `flights.ron`; an unreadable or unparsable file starts fresh. Errors
/// only when the legacy login-owned format cannot be imported (Helix failure),
/// leaving the file untouched.
pub(crate) async fn load_tracker_state(
    data_dir: &Path,
    users: &dyn UserLookup,
) -> eyre::Result<FlightTrackerState> {
    let path = data_dir.join(FLIGHTS_FILENAME);
    match fs::read_to_string(&path).await {
        Ok(contents) => match ron::from_str::<FlightTrackerState>(&contents) {
            Ok(mut state) => {
                let cleared_pending_hexes = clear_pending_callsign_hexes(&mut state);
                let migrated_target_confirmations = migrate_target_confirmations(&mut state);
                seed_missing_aliases(&mut state);
                let backfilled_visible_anchors = backfill_visible_anchor(&mut state);
                // MIGRATION(user-ids): legacy owners carry only a login — remove when every
                // production store has been loaded once in the id format
                if state.flights.iter().any(|f| f.tracked_by_id.is_empty()) {
                    migrate_owner_ids(&mut state, users).await?;
                    user_ids::backup_legacy(&path)?;
                    crate::util::persist::atomic_save_ron_async(&state, &path)
                        .await
                        .wrap_err("failed to save migrated flight tracker state")?;
                }
                info!(
                    flights = state.flights.len(),
                    cleared_pending_hexes,
                    migrated_target_confirmations,
                    backfilled_visible_anchors,
                    "Loaded flight tracker state from {}",
                    path.display()
                );
                Ok(state)
            }
            Err(e) => {
                crate::log_handled!(
                    warn,
                    e,
                    "Failed to parse flight tracker state, starting fresh"
                );
                Ok(FlightTrackerState::default())
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            info!("No flight tracker state file found, starting fresh");
            Ok(FlightTrackerState::default())
        }
        Err(e) => {
            crate::log_handled!(
                warn,
                e,
                "Failed to read flight tracker state, starting fresh"
            );
            Ok(FlightTrackerState::default())
        }
    }
}

pub(crate) async fn save_tracker_state(data_dir: &Path, state: &FlightTrackerState) {
    let path = data_dir.join(FLIGHTS_FILENAME);
    match crate::util::persist::atomic_save_ron_async(state, &path).await {
        Ok(()) => tracing::debug!(
            flights = state.flights.len(),
            "Saved flight tracker state to {}",
            path.display()
        ),
        Err(e) => crate::log_handled!(error, e, "Failed to save flight tracker state"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aviation::tracker::test_support::{dt, tracked_flight};
    use crate::twitch::helix_users::UserLookupError;
    use std::collections::HashMap;

    /// Knows `alice` → `1001`; `down` fails every call like an unreachable Helix.
    struct Lookup {
        down: bool,
    }

    #[async_trait::async_trait]
    impl UserLookup for Lookup {
        async fn user_id_by_login(&self, login: &str) -> Result<Option<String>, UserLookupError> {
            if self.down {
                return Err(UserLookupError::MissingToken);
            }
            Ok((login == "alice").then(|| "1001".to_owned()))
        }

        async fn logins_by_ids(
            &self,
            _ids: &[&str],
        ) -> Result<HashMap<String, String>, UserLookupError> {
            unreachable!("load never resolves ids")
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixtures seed files directly"
    )]
    fn write_legacy(dir: &Path) -> String {
        let mut ghost = tracked_flight();
        ghost.tracked_by = "ghost".to_owned();
        let state = FlightTrackerState {
            flights: vec![tracked_flight(), ghost],
            flight_info_cache: Vec::new(),
        };
        let mut text = ron::to_string(&state).unwrap();
        text = text.replace("tracked_by_id:\"1001\",", "");
        assert!(!text.contains("tracked_by_id"));
        std::fs::write(dir.join(FLIGHTS_FILENAME), &text).unwrap();
        text
    }

    #[tokio::test]
    async fn legacy_owners_migrate_to_ids_and_unknown_owner_is_dropped() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = write_legacy(dir.path());

        let state = load_tracker_state(dir.path(), &Lookup { down: false })
            .await
            .unwrap();
        assert_eq!(state.flights.len(), 1);
        assert_eq!(state.flights[0].tracked_by, "alice");
        assert_eq!(state.flights[0].tracked_by_id, "1001");

        let backup = std::fs::read_to_string(dir.path().join("flights.pre-user-ids.ron")).unwrap();
        assert_eq!(backup, legacy);
        let reloaded = load_tracker_state(dir.path(), &Lookup { down: true })
            .await
            .unwrap();
        assert_eq!(reloaded.flights[0].tracked_by_id, "1001");
    }

    #[tokio::test]
    async fn legacy_load_fails_and_keeps_file_when_helix_is_down() {
        let dir = tempfile::TempDir::new().unwrap();
        let legacy = write_legacy(dir.path());

        assert!(
            load_tracker_state(dir.path(), &Lookup { down: true })
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(FLIGHTS_FILENAME)).unwrap(),
            legacy
        );
        assert!(!dir.path().join("flights.pre-user-ids.ron").exists());
    }

    #[test]
    fn migrate_target_confirmations_preserves_visible_last_seen_anchor() {
        let last_seen = dt("2026-04-18T12:01:00Z");
        let mut state = FlightTrackerState {
            flights: vec![tracked_flight()],
            flight_info_cache: Vec::new(),
        };

        assert_eq!(migrate_target_confirmations(&mut state), 0);
        assert_eq!(state.flights[0].last_seen, Some(last_seen));
        assert_eq!(
            state.flights[0].target_confirmation,
            TargetConfirmation::AircraftVisible
        );
    }

    #[test]
    fn backfill_visible_anchor_prefers_last_adsb_poll_for_visible_flight() {
        let last_adsb_poll_at = dt("2026-04-18T12:32:00Z");
        let mut flight = tracked_flight();
        flight.last_visible_at = None;
        assert_eq!(
            flight.target_confirmation,
            TargetConfirmation::AircraftVisible
        );
        let mut state = FlightTrackerState {
            flights: vec![flight],
            flight_info_cache: Vec::new(),
        };

        assert_eq!(backfill_visible_anchor(&mut state), 1);
        assert_eq!(state.flights[0].last_visible_at, Some(last_adsb_poll_at));
        assert_eq!(backfill_visible_anchor(&mut state), 0);
    }

    #[test]
    fn backfill_visible_anchor_falls_back_to_last_seen_without_poll_timestamp() {
        let last_seen = dt("2026-04-18T12:01:00Z");
        let mut flight = tracked_flight();
        flight.last_visible_at = None;
        flight.last_adsb_poll_at = None;
        let mut state = FlightTrackerState {
            flights: vec![flight],
            flight_info_cache: Vec::new(),
        };

        assert_eq!(backfill_visible_anchor(&mut state), 1);
        assert_eq!(state.flights[0].last_visible_at, Some(last_seen));
    }

    #[test]
    fn backfill_visible_anchor_skips_pending_flight_without_last_seen() {
        let mut flight = tracked_flight();
        flight.last_seen = None;
        flight.last_visible_at = None;
        let mut state = FlightTrackerState {
            flights: vec![flight],
            flight_info_cache: Vec::new(),
        };

        assert_eq!(backfill_visible_anchor(&mut state), 0);
        assert_eq!(state.flights[0].last_visible_at, None);
    }
}
