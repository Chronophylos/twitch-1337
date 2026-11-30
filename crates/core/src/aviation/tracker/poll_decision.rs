//! Poll Decision: pure outcome for one Tracked Flight given poll readiness
//! and, when Due, an Observation — either Pending Expired or Advance.
//!
//! See CONTEXT.md "Poll Decision". No I/O. Sibling of Advance (Observation-only).

use jiff::Timestamp;
use tracing::error;

use super::TrackedFlight;
use super::advance::{Emit, FlightUpdate, Observation, RemovalReason, advance_flight};
use super::decision_event::FlightTrackerDebugEvent;
use super::schedule::PollReadiness;

/// First-pass plan for the poll sweep. Encodes Skip / expire effects / go fetch.
#[derive(Debug)]
pub(crate) enum PollPlan {
    /// `NotDue` — skip this Tracked Flight for this sweep.
    Skip,
    /// `Expired` — Pending Expired effects already decided. No ADS-B.
    Apply(FlightUpdate),
    /// `Due` — caller must build an Observation, then call [`decide_poll`].
    Due,
}

/// Common-caller entry: readiness → plan. Does not call `poll_readiness`.
///
/// `Due` never requires an Observation here — that is the fetch signal.
/// I1 (Due ⇒ Observation) applies only to [`decide_poll`].
pub(crate) fn poll_plan(
    flight: &TrackedFlight,
    readiness: PollReadiness,
    now: Timestamp,
) -> PollPlan {
    match readiness {
        PollReadiness::NotDue(_) => PollPlan::Skip,
        PollReadiness::Expired => PollPlan::Apply(pending_expired_update(flight, now)),
        PollReadiness::Due => PollPlan::Due,
    }
}

/// Full Poll Decision. Mutates the Tracked Flight only on the Due → Advance path.
///
/// | readiness | observation | result |
/// |---|---|---|
/// | `NotDue` | ignored | `None` |
/// | `Expired` | ignored | `Some` Pending Expired effects |
/// | `Due` | `Some(obs)` | `Some(advance_flight(...))` |
/// | `Due` | `None` | I1 precondition — `debug_assert`; release: log + `None` |
pub(crate) fn decide_poll(
    flight: &mut TrackedFlight,
    readiness: PollReadiness,
    observation: Option<&Observation>,
    now: Timestamp,
) -> Option<FlightUpdate> {
    match readiness {
        PollReadiness::NotDue(_) => None,
        PollReadiness::Expired => Some(pending_expired_update(flight, now)),
        PollReadiness::Due => match observation {
            Some(obs) => Some(advance_flight(flight, obs, now)),
            None => {
                debug_assert!(
                    false,
                    "Poll Decision Due requires an Observation (caller must fetch first)"
                );
                error!(
                    identifier = %flight.identifier,
                    "Poll Decision Due without Observation; skipping Advance"
                );
                None
            }
        },
    }
}

fn pending_expired_update(flight: &TrackedFlight, _now: Timestamp) -> FlightUpdate {
    let mut update = FlightUpdate::default();
    update.debug.push(FlightTrackerDebugEvent::tracking_removal(
        flight,
        "pending_expired",
        None,
    ));
    update.emits.push(Emit::PendingExpired);
    update.removal = Some(RemovalReason::PendingExpired);
    update
}
