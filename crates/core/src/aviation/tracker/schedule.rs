use jiff::civil::{Date, Time};
use jiff::tz::Offset;
use jiff::{SignedDuration, Timestamp};
use tokio::time::Duration;

use crate::aviation::airport_coords;

use super::{TargetConfirmation, TrackedFlight};

const PENDING_POLL_60_SEC: Duration = Duration::from_secs(60);
const PENDING_POLL_2_MIN: Duration = Duration::from_secs(120);
const PENDING_POLL_5_MIN: Duration = Duration::from_secs(300);
const PENDING_POLL_10_MIN: Duration = Duration::from_secs(600);
const PENDING_POLL_15_MIN: Duration = Duration::from_secs(900);
const PENDING_POLL_30_MIN: Duration = Duration::from_secs(1800);

const PENDING_SCHEDULED_WAKE_BEFORE: SignedDuration = SignedDuration::from_hours(3);
const PENDING_SCHEDULED_LOCK_IN_BEFORE: SignedDuration = SignedDuration::from_hours(1);
const PENDING_SCHEDULED_HUNT_BEFORE: SignedDuration = SignedDuration::from_mins(30);
const PENDING_SCHEDULED_NEAR_AFTER: SignedDuration = SignedDuration::from_mins(45);
const PENDING_SCHEDULED_MID_AFTER: SignedDuration = SignedDuration::from_hours(3);
const PENDING_SCHEDULED_EXPIRE_AFTER: SignedDuration = SignedDuration::from_hours(12);
const PENDING_UNKNOWN_FAST_AFTER_TRACK: SignedDuration = SignedDuration::from_mins(10);
const PENDING_UNKNOWN_NORMAL_AFTER_TRACK: SignedDuration = SignedDuration::from_hours(6);
const PENDING_UNKNOWN_EXPIRE_AFTER: SignedDuration = SignedDuration::from_hours(24);

/// Wait between schedule lookups for a flight tracked by date. Aviationstack
/// free plan has 100 requests a month.
const SCHEDULE_LOOKUP_INTERVAL: SignedDuration = SignedDuration::from_hours(6);
/// Slack around the departure day, whose time zone is only estimated.
const DEPARTURE_DAY_MARGIN: SignedDuration = SignedDuration::from_hours(4);

use super::{FlightPhase, POLL_FAST, POLL_NORMAL, POLL_SLOW};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingPollSchedule {
    Active {
        interval: Duration,
        starts_at: Timestamp,
        refresh_at: Option<Timestamp>,
        expires_at: Timestamp,
    },
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollReadiness {
    Due,
    NotDue(Timestamp),
    Expired,
}

fn add_duration(time: Timestamp, duration: Duration) -> Timestamp {
    time + SignedDuration::try_from(duration).unwrap_or(SignedDuration::ZERO)
}

pub(crate) fn is_pending_adsb(flight: &TrackedFlight) -> bool {
    flight.target_confirmation == TargetConfirmation::Pending
        || (flight.target_confirmation == TargetConfirmation::AircraftVisible
            && flight.last_visible_at.is_none())
}

/// Pending on ADS-B with no Aviationstack schedule: such a flight holds its
/// slot for the `PENDING_UNKNOWN_EXPIRE_AFTER` window. A flight tracked by date
/// has no schedule yet; a known route shows that its number exists.
pub(crate) fn is_pending_unknown(flight: &TrackedFlight) -> bool {
    is_pending_adsb(flight)
        && flight.scheduled_departure_at.is_none()
        && (flight.flight_date.is_none() || flight.route.is_none())
}

/// The departure date of a flight whose schedule for that day is still unknown.
pub(crate) fn awaited_date(flight: &TrackedFlight) -> Option<Date> {
    flight
        .flight_date
        .filter(|_| flight.scheduled_departure_at.is_none() && is_pending_adsb(flight))
}

/// When to look up the schedule for `date`: the day at the departure airport,
/// plus a margin. The baked airport table has no time zones, so the offset is
/// estimated from the longitude; without a route the day is Berlin's.
fn schedule_lookup_window(flight: &TrackedFlight, date: Date) -> (Timestamp, Timestamp) {
    let midnight = date.to_datetime(Time::midnight());
    let day_start = flight
        .route
        .as_ref()
        .and_then(|(origin, _)| airport_coords(origin))
        .and_then(|(_, lon, _)| {
            let offset = Offset::from_seconds((lon * 240.0) as i32).ok()?;
            offset.to_timestamp(midnight).ok()
        })
        .unwrap_or_else(|| crate::util::resolve_berlin_time(midnight).timestamp());
    (
        day_start - DEPARTURE_DAY_MARGIN,
        day_start + SignedDuration::from_hours(24) + DEPARTURE_DAY_MARGIN,
    )
}

/// Readiness of the next schedule lookup, not of an ADS-B poll.
fn schedule_lookup_readiness(flight: &TrackedFlight, date: Date, now: Timestamp) -> PollReadiness {
    let (starts_at, ends_at) = schedule_lookup_window(flight, date);
    // A past date still gets its first lookup: the flight may be in the air.
    let next_at = flight
        .schedule_checked_at
        .map_or(starts_at, |at| at + SCHEDULE_LOOKUP_INTERVAL);
    if flight.schedule_checked_at.is_some() && now >= ends_at {
        PollReadiness::Expired
    } else if next_at <= now {
        PollReadiness::Due
    } else {
        PollReadiness::NotDue(next_at.min(ends_at))
    }
}

pub(crate) fn live_poll_interval(flight: &TrackedFlight) -> Duration {
    if flight.signal_gap {
        POLL_SLOW
    } else if flight.polls_since_change < 5
        || matches!(
            flight.phase,
            FlightPhase::Takeoff | FlightPhase::Approach | FlightPhase::Landing
        )
    {
        POLL_FAST
    } else if matches!(flight.phase, FlightPhase::Climb | FlightPhase::Descent) {
        POLL_NORMAL
    } else {
        POLL_SLOW
    }
}

fn pending_unknown_poll_schedule(flight: &TrackedFlight, now: Timestamp) -> PendingPollSchedule {
    let expires_at = flight.tracked_at + PENDING_UNKNOWN_EXPIRE_AFTER;
    if now >= expires_at {
        return PendingPollSchedule::Expired;
    }

    let age = now.duration_since(flight.tracked_at);
    let interval = if age < PENDING_UNKNOWN_FAST_AFTER_TRACK {
        PENDING_POLL_2_MIN
    } else if age < PENDING_UNKNOWN_NORMAL_AFTER_TRACK {
        PENDING_POLL_10_MIN
    } else {
        PENDING_POLL_30_MIN
    };

    PendingPollSchedule::Active {
        interval,
        starts_at: flight.tracked_at,
        refresh_at: None,
        expires_at,
    }
}

pub(crate) fn pending_poll_schedule(flight: &TrackedFlight, now: Timestamp) -> PendingPollSchedule {
    if let Some(scheduled_departure_at) = flight.scheduled_departure_at {
        let expires_at = scheduled_departure_at + PENDING_SCHEDULED_EXPIRE_AFTER;
        if flight.tracked_at >= expires_at {
            return pending_unknown_poll_schedule(flight, now);
        }
        if now >= expires_at {
            return PendingPollSchedule::Expired;
        }

        let until_departure = scheduled_departure_at.duration_since(now);
        let since_departure = now.duration_since(scheduled_departure_at);
        let wake_at = scheduled_departure_at - PENDING_SCHEDULED_WAKE_BEFORE;
        let lock_in_at = scheduled_departure_at - PENDING_SCHEDULED_LOCK_IN_BEFORE;
        let hunt_at = scheduled_departure_at - PENDING_SCHEDULED_HUNT_BEFORE;
        let near_after_ends_at = scheduled_departure_at + PENDING_SCHEDULED_NEAR_AFTER;
        let mid_after_ends_at = scheduled_departure_at + PENDING_SCHEDULED_MID_AFTER;
        let (interval, starts_at, refresh_at) = if until_departure > PENDING_SCHEDULED_WAKE_BEFORE {
            (PENDING_POLL_15_MIN, wake_at, Some(wake_at))
        } else if until_departure > PENDING_SCHEDULED_LOCK_IN_BEFORE {
            (PENDING_POLL_15_MIN, wake_at, Some(lock_in_at))
        } else if until_departure > PENDING_SCHEDULED_HUNT_BEFORE {
            (PENDING_POLL_5_MIN, lock_in_at, Some(hunt_at))
        } else if now <= scheduled_departure_at {
            (PENDING_POLL_60_SEC, hunt_at, Some(scheduled_departure_at))
        } else if since_departure <= PENDING_SCHEDULED_NEAR_AFTER {
            (
                PENDING_POLL_2_MIN,
                scheduled_departure_at,
                Some(near_after_ends_at),
            )
        } else if since_departure <= PENDING_SCHEDULED_MID_AFTER {
            (
                PENDING_POLL_5_MIN,
                near_after_ends_at,
                Some(mid_after_ends_at),
            )
        } else {
            (PENDING_POLL_15_MIN, mid_after_ends_at, None)
        };

        return PendingPollSchedule::Active {
            interval,
            starts_at,
            refresh_at,
            expires_at,
        };
    }

    pending_unknown_poll_schedule(flight, now)
}

pub(crate) fn next_due_after_last_poll(
    last_adsb_poll_at: Option<Timestamp>,
    interval: Duration,
    now: Timestamp,
) -> Timestamp {
    last_adsb_poll_at
        .map(|last_poll| add_duration(last_poll, interval))
        .unwrap_or(now)
}

/// Readiness of the flight's next lookup: its schedule while [`awaited_date`]
/// is set, ADS-B otherwise.
pub(crate) fn poll_readiness(flight: &TrackedFlight, now: Timestamp) -> PollReadiness {
    if let Some(date) = awaited_date(flight) {
        return schedule_lookup_readiness(flight, date, now);
    }
    let next_due = if is_pending_adsb(flight) {
        match pending_poll_schedule(flight, now) {
            PendingPollSchedule::Expired => return PollReadiness::Expired,
            PendingPollSchedule::Active {
                interval,
                starts_at,
                refresh_at,
                expires_at,
            } => {
                let due_at = next_due_after_last_poll(flight.last_adsb_poll_at, interval, now);
                let mut due_at = due_at.max(starts_at);
                if let Some(refresh_at) = refresh_at
                    && refresh_at > now
                    && refresh_at < due_at
                {
                    due_at = refresh_at;
                }
                if due_at <= expires_at {
                    due_at
                } else {
                    expires_at
                }
            }
        }
    } else {
        next_due_after_last_poll(flight.last_adsb_poll_at, live_poll_interval(flight), now)
    };

    if next_due <= now {
        PollReadiness::Due
    } else {
        PollReadiness::NotDue(next_due)
    }
}

pub(crate) fn next_poll_at(flights: &[TrackedFlight], now: Timestamp) -> Option<Timestamp> {
    flights
        .iter()
        .map(|flight| match poll_readiness(flight, now) {
            PollReadiness::Due | PollReadiness::Expired => now,
            PollReadiness::NotDue(next_at) => next_at,
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aviation::tracker::test_support::{dt, pending_flight, tracked_flight};

    #[test]
    fn pending_poll_interval_ramps_around_departure_and_expires() {
        let sched = Some(dt("2026-04-18T12:00:00Z"));
        // (scheduled departure, now, expected interval secs; None = expired).
        // `pending_flight` is tracked at 10:00.
        for (departure, now, expected) in [
            (sched, "2026-04-18T05:59:00Z", Some(900)),
            (sched, "2026-04-18T09:01:00Z", Some(900)),
            (sched, "2026-04-18T11:01:00Z", Some(300)),
            (sched, "2026-04-18T11:31:00Z", Some(60)),
            (sched, "2026-04-18T13:00:00Z", Some(300)),
            (sched, "2026-04-18T15:01:00Z", Some(900)),
            (sched, "2026-04-19T00:00:00Z", None),
            (None, "2026-04-18T10:05:00Z", Some(120)),
            (None, "2026-04-18T10:10:00Z", Some(600)),
            (None, "2026-04-18T16:00:00Z", Some(1800)),
            (None, "2026-04-19T10:00:00Z", None),
        ] {
            let flight = TrackedFlight {
                scheduled_departure_at: departure,
                ..pending_flight()
            };
            let interval = match pending_poll_schedule(&flight, dt(now)) {
                PendingPollSchedule::Active { interval, .. } => Some(interval.as_secs()),
                PendingPollSchedule::Expired => None,
            };
            assert_eq!(interval, expected, "{departure:?} at {now}");
        }
    }

    #[test]
    fn schedule_lookups_cover_the_departure_day_at_the_origin() {
        use PollReadiness::{Due, Expired, NotDue};
        // Midnight on the 20th is 22:00Z in Berlin, about 05:00Z in New York
        // and 14:40Z in Tokyo, by longitude.
        // (origin, last lookup, now, expected)
        for (origin, checked, now, expected) in [
            (
                None,
                None,
                "2026-04-18T10:00:00Z",
                NotDue(dt("2026-04-19T18:00:00Z")),
            ),
            (None, None, "2026-04-19T18:00:00Z", Due),
            (Some("RJTT"), None, "2026-04-19T11:00:00Z", Due),
            (Some("KJFK"), None, "2026-04-19T18:00:00Z", {
                let day = pending_flight_from("KJFK");
                NotDue(schedule_lookup_window(&day, DAY).0)
            }),
            (
                None,
                Some("2026-04-19T18:00:00Z"),
                "2026-04-19T19:00:00Z",
                NotDue(dt("2026-04-20T00:00:00Z")),
            ),
            // The last lookup of the day still happens before giving up.
            (
                None,
                Some("2026-04-20T18:00:00Z"),
                "2026-04-21T00:00:00Z",
                Due,
            ),
            (
                None,
                Some("2026-04-21T00:00:00Z"),
                "2026-04-21T02:00:00Z",
                Expired,
            ),
        ] {
            let flight = TrackedFlight {
                schedule_checked_at: checked.map(dt),
                ..origin.map_or_else(dated_flight, pending_flight_from)
            };
            assert_eq!(
                poll_readiness(&flight, dt(now)),
                expected,
                "{origin:?} checked {checked:?} at {now}"
            );
        }
    }

    const DAY: Date = Date::constant(2026, 4, 20);

    fn dated_flight() -> TrackedFlight {
        TrackedFlight {
            flight_date: Some(DAY),
            ..pending_flight()
        }
    }

    fn pending_flight_from(origin: &str) -> TrackedFlight {
        TrackedFlight {
            route: Some((origin.to_string(), "EDDF".to_string())),
            ..dated_flight()
        }
    }

    #[test]
    fn next_poll_at_follows_schedule_boundaries_and_last_poll() {
        // (scheduled departure, last ADS-B poll, now, expected wake-up)
        for (departure, last_poll, now, expected) in [
            // Far ahead: sleep until 3 h before departure.
            (
                "2026-04-18T15:00:00Z",
                None,
                "2026-04-18T10:00:00Z",
                "2026-04-18T12:00:00Z",
            ),
            // Wake at the 1 h cadence boundary, not after the 15 min interval.
            (
                "2026-04-18T12:00:00Z",
                Some("2026-04-18T10:50:00Z"),
                "2026-04-18T10:59:00Z",
                "2026-04-18T11:00:00Z",
            ),
            // Hunt window: 60 s after the last poll.
            (
                "2026-04-18T10:30:00Z",
                Some("2026-04-18T10:00:00Z"),
                "2026-04-18T10:00:00Z",
                "2026-04-18T10:01:00Z",
            ),
        ] {
            let flight = TrackedFlight {
                scheduled_departure_at: Some(dt(departure)),
                last_adsb_poll_at: last_poll.map(dt),
                ..pending_flight()
            };
            assert_eq!(
                next_poll_at(&[flight], dt(now)),
                Some(dt(expected)),
                "{departure} at {now}"
            );
        }
    }

    #[test]
    fn next_poll_at_keeps_live_fast_interval_for_recent_changes() {
        let now = dt("2026-04-18T10:00:00Z");
        let flight = TrackedFlight {
            target_confirmation: TargetConfirmation::ConfirmedByCallsign,
            last_seen: Some(now),
            last_adsb_poll_at: Some(now),
            ..pending_flight()
        };
        assert_eq!(
            next_poll_at(&[flight], now),
            Some(dt("2026-04-18T10:00:30Z"))
        );
    }

    #[test]
    fn aircraft_visible_without_target_confirmation_uses_live_polling_after_pending_expiry() {
        let mut flight = tracked_flight();
        flight.target_confirmation = TargetConfirmation::AircraftVisible;
        flight.last_seen = None;
        flight.last_visible_at = Some(dt("2026-04-18T23:58:00Z"));
        flight.last_adsb_poll_at = Some(dt("2026-04-18T23:58:00Z"));

        assert_eq!(
            poll_readiness(&flight, dt("2026-04-19T00:01:00Z")),
            PollReadiness::Due
        );
    }

    #[test]
    fn aircraft_visible_without_visibility_anchor_can_still_expire_as_pending() {
        let mut flight = tracked_flight();
        flight.target_confirmation = TargetConfirmation::AircraftVisible;
        flight.last_seen = None;
        flight.last_visible_at = None;
        flight.last_adsb_poll_at = Some(dt("2026-04-18T23:58:00Z"));

        assert_eq!(
            poll_readiness(&flight, dt("2026-04-19T00:01:00Z")),
            PollReadiness::Expired
        );
    }
}
