//! Trigger model.
//!
//! Two variants:
//! - `Interval` — fires every `every` at wall-clock multiples, restarting
//!   at each Berlin midnight, optionally restricted to a within-day window
//!   and a set of weekdays. An `every` over [`MAX_INTERVAL`] only has the
//!   midnight slot; saving refuses one.
//! - `Calendar` — fires at a fixed `at` on each listed weekday (empty
//!   set means every day).

use std::time::Duration;

use jiff::{
    SignedDuration, ToSpan, ZonedDateTime,
    civil::{DateTime, Time},
    tz::AmbiguousOffset,
};
use serde::{Deserialize, Serialize};

use super::weekday::WeekdaySet;
use crate::util::{BERLIN, to_berlin};

const SECS_PER_DAY: i64 = 86_400;
/// Length of the repeated hour when Berlin leaves summer time.
const FOLD_LENGTH: Duration = Duration::from_secs(3600);
/// Longest `Interval::every` a save accepts: past a day only the midnight
/// slot is left, which a `Calendar` trigger says plainly.
pub const MAX_INTERVAL: Duration = Duration::from_secs(86_400);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    Interval {
        #[serde(with = "super::interval_serde")]
        every: Duration,
        #[serde(default)]
        days: WeekdaySet,
        #[serde(default)]
        active_from: Option<Time>,
        #[serde(default)]
        active_to: Option<Time>,
    },
    Calendar {
        #[serde(default)]
        days: WeekdaySet,
        at: Time,
    },
}

impl Trigger {
    /// Next instant strictly > `now` when this trigger should fire, or `None`
    /// when it never fires again: the next slot falls outside jiff's supported
    /// date range (e.g. a user-entered `start_date` at the end of time), or an
    /// `Interval` has no slot inside its active window (see
    /// [`Self::has_slot_in_window`], which saving enforces).
    /// All arithmetic is Berlin-local; the returned `ZonedDateTime` is
    /// always in Europe/Berlin.
    ///
    /// DST: a slot in the spring-forward gap moves one hour later. A slot in
    /// the fall-back fold uses the first occurrence; intervals of an hour or
    /// less also fire on the second.
    pub fn next_fire_after(&self, now: ZonedDateTime) -> Option<ZonedDateTime> {
        let now = to_berlin(now.timestamp());
        match self {
            Trigger::Interval {
                every,
                days,
                active_from,
                active_to,
            } => next_interval(now, *every, *days, *active_from, *active_to),
            Trigger::Calendar { days, at } => next_calendar(now, *days, *at),
        }
    }

    /// Whether an `Interval` has any wall-clock slot inside its active window
    /// (every 12h with 08:00–10:00 has none: its slots are 00:00 and 12:00).
    /// `Calendar` always has one. Counted on the local clock, like
    /// [`Self::next_fire_after`], without DST shifts.
    pub fn has_slot_in_window(&self) -> bool {
        match self {
            Trigger::Interval {
                every,
                active_from,
                active_to,
                ..
            } => (0..SECS_PER_DAY)
                .step_by(usize::try_from(every.as_secs().max(1)).unwrap_or(usize::MAX))
                .any(|slot| {
                    in_window(
                        Time::MIN.wrapping_add(SignedDuration::from_secs(slot)),
                        *active_from,
                        *active_to,
                    )
                }),
            Trigger::Calendar { .. } => true,
        }
    }
}

fn next_interval(
    now: ZonedDateTime,
    every: Duration,
    days: WeekdaySet,
    active_from: Option<Time>,
    active_to: Option<Time>,
) -> Option<ZonedDateTime> {
    // A DST day has 23 or 25 hours, so slots must be counted on the local
    // clock. Adding real seconds to midnight shifts them by the DST offset.
    let repeat_in_fold = every <= FOLD_LENGTH;
    for offset in 0..=7 {
        let date = now.date().checked_add(offset.days()).ok()?;
        if !days.allows(date.weekday()) {
            continue;
        }
        let midnight = date.to_datetime(Time::MIN);
        let next = (0..SECS_PER_DAY)
            .step_by(every.as_secs() as usize)
            .map(|slot| midnight + SignedDuration::from_secs(slot))
            .filter(|naive| in_window(naive.time(), active_from, active_to))
            .flat_map(|naive| slot_instants(naive, repeat_in_fold))
            .flatten()
            .filter(|t| *t > now)
            .min();
        if let Some(next) = next {
            return Some(next);
        }
    }
    // Every allowed weekday was scanned and no slot landed in the window, so
    // none ever will (e.g. every 12h, 08:00-10:00). Saving rejects this; a
    // file written before that rule just never fires.
    None
}

/// Real instants for one local slot. In the autumn fold a slot exists twice;
/// the second one is only used when the interval is short enough that skipping
/// it would leave a silent hour. A slot in the spring gap moves one hour later.
fn slot_instants(naive: DateTime, repeat_in_fold: bool) -> [Option<ZonedDateTime>; 2] {
    match berlin_local(naive) {
        Local::Single(t) => [Some(t), None],
        Local::Ambiguous(first, second) => [Some(first), repeat_in_fold.then_some(second)],
        Local::None => [
            berlin_local(naive + SignedDuration::from_hours(1)).earliest(),
            None,
        ],
    }
}

/// How a Berlin wall-clock time maps to real instants.
enum Local {
    Single(ZonedDateTime),
    /// Fall-back fold: (first, second) occurrence.
    Ambiguous(ZonedDateTime, ZonedDateTime),
    /// Spring-forward gap: the wall-clock time never happens.
    None,
}

impl Local {
    fn earliest(self) -> Option<ZonedDateTime> {
        match self {
            Local::Single(t) | Local::Ambiguous(t, _) => Some(t),
            Local::None => None,
        }
    }
}

fn berlin_local(naive: DateTime) -> Local {
    let at = |offset: jiff::tz::Offset| offset.to_timestamp(naive).ok().map(to_berlin);
    match BERLIN.to_ambiguous_timestamp(naive).offset() {
        AmbiguousOffset::Unambiguous { offset } => at(offset).map_or(Local::None, Local::Single),
        AmbiguousOffset::Fold { before, after } => match (at(before), at(after)) {
            (Some(first), Some(second)) => Local::Ambiguous(first, second),
            _ => Local::None,
        },
        AmbiguousOffset::Gap { .. } => Local::None,
    }
}

fn next_calendar(now: ZonedDateTime, days: WeekdaySet, at: Time) -> Option<ZonedDateTime> {
    // Day +7 is today's weekday again with a later instant, so any allowed
    // weekday yields a slot inside the scan.
    for offset in 0..=7 {
        let date = now.date().checked_add(offset.days()).ok()?;
        if !days.allows(date.weekday()) {
            continue;
        }
        if let [Some(t), _] = slot_instants(date.to_datetime(at), false)
            && t > now
        {
            return Some(t);
        }
    }
    None
}

fn in_window(t: Time, from: Option<Time>, to: Option<Time>) -> bool {
    match (from, to) {
        (Some(f), Some(e)) => {
            if e < f {
                // Wraps midnight (e.g. 22:00–02:00).
                t >= f || t < e
            } else {
                t >= f && t < e
            }
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::Weekday::{self, Friday, Monday, Thursday, Tuesday, Wednesday};

    fn t(h: i8, m: i8) -> Time {
        jiff::civil::time(h, m, 0, 0)
    }

    /// `days` empty means every day; `window` is in whole hours.
    fn interval(every_mins: u64, days: &[Weekday], window: Option<(i8, i8)>) -> Trigger {
        Trigger::Interval {
            every: Duration::from_secs(every_mins * 60),
            days: weekdays(days),
            active_from: window.map(|w| t(w.0, 0)),
            active_to: window.map(|w| t(w.1, 0)),
        }
    }

    fn calendar(days: &[Weekday], at: Time) -> Trigger {
        Trigger::Calendar {
            days: weekdays(days),
            at,
        }
    }

    fn weekdays(days: &[Weekday]) -> WeekdaySet {
        let mut set = WeekdaySet::default();
        for day in days {
            set.insert(*day);
        }
        set
    }

    /// Berlin local time, e.g. `2026-05-28 09:17`.
    fn berlin(now: &str) -> ZonedDateTime {
        now.parse::<DateTime>()
            .expect("datetime")
            .to_zoned_datetime(BERLIN.clone())
            .expect("valid")
    }

    /// (case, trigger, now, consecutive fires as `day HH:MM zone`)
    type Case = (&'static str, Trigger, &'static str, &'static [&'static str]);

    /// Walks each case like the runner does: every search starts from the
    /// previous fire.
    fn assert_fires(cases: &[Case]) {
        for (case, trig, now, want) in cases {
            let mut now = berlin(now);
            let got: Vec<String> = want
                .iter()
                .map(|_| {
                    now = trig.next_fire_after(now.clone()).expect(case);
                    now.strftime("%d %H:%M %Z").to_string()
                })
                .collect();
            assert_eq!(got, *want, "{case}");
        }
    }

    #[test]
    fn triggers_round_trip_in_ron() {
        for t in [
            interval(30, &[], Some((8, 23))),
            calendar(&[Thursday], t(20, 0)),
        ] {
            let s = ron::to_string(&t).expect("ser");
            let back: Trigger = ron::from_str(&s).expect("de");
            assert_eq!(t, back);
        }
    }

    // 2026-05-28 is a Thursday.
    #[test]
    fn interval_next_fires() {
        let tue_thu = &[Tuesday, Thursday];
        assert_fires(&[
            (
                "aligned to the wall clock",
                interval(30, &[], None),
                "2026-05-28 09:17",
                &["28 09:30 CEST"],
            ),
            (
                "strictly after now on a slot",
                interval(30, &[], None),
                "2026-05-28 09:30",
                &["28 10:00 CEST"],
            ),
            (
                "before the window",
                interval(60, &[], Some((8, 18))),
                "2026-05-28 06:30",
                &["28 08:00 CEST"],
            ),
            (
                "after the window",
                interval(60, &[], Some((8, 18))),
                "2026-05-28 19:30",
                &["29 08:00 CEST"],
            ),
            (
                "window spanning midnight",
                interval(60, &[], Some((22, 2))),
                "2026-05-28 23:30",
                &["29 00:00 CEST"],
            ),
            (
                "today is an allowed day",
                interval(60, tue_thu, None),
                "2026-05-28 17:30",
                &["28 18:00 CEST"],
            ),
            (
                "rolls to the next allowed day",
                interval(60, tue_thu, None),
                "2026-05-29 09:00",
                &["02 00:00 CEST"],
            ),
            (
                "allowed days and window combined",
                interval(30, tue_thu, Some((18, 23))),
                "2026-05-29 10:00",
                &["02 18:00 CEST"],
            ),
            (
                "not dividing a day restarts at midnight",
                interval(420, &[], None),
                "2026-06-10 20:00",
                &["10 21:00 CEST", "11 00:00 CEST", "11 07:00 CEST"],
            ),
            (
                "not dividing a day keeps its slots inside a window",
                interval(300, &[], Some((8, 18))),
                "2026-06-10 16:00",
                &["11 10:00 CEST", "11 15:00 CEST"],
            ),
        ]);
    }

    #[test]
    fn calendar_next_fires() {
        assert_fires(&[
            (
                "daily, still ahead today",
                calendar(&[], t(20, 0)),
                "2026-05-28 09:00",
                &["28 20:00 CEST"],
            ),
            (
                "daily, already past today",
                calendar(&[], t(20, 0)),
                "2026-05-28 21:00",
                &["29 20:00 CEST"],
            ),
            (
                "weekly, already past today",
                calendar(&[Thursday], t(20, 0)),
                "2026-05-28 21:00",
                &["04 20:00 CEST"],
            ),
            (
                "several weekdays",
                calendar(&[Monday, Wednesday, Friday], t(9, 0)),
                "2026-05-26 10:00",
                &["27 09:00 CEST"],
            ),
        ]);
    }

    // Berlin skips 02:00-03:00 on 2026-03-29 and repeats it on 2026-10-25.
    #[test]
    fn dst_changes_keep_wall_clock_slots() {
        assert_fires(&[
            (
                "calendar slot in the spring gap moves an hour later",
                calendar(&[], t(2, 30)),
                "2026-03-28 23:00",
                &["29 03:30 CEST"],
            ),
            (
                "calendar slot in the fold fires on the first occurrence only",
                calendar(&[], t(2, 30)),
                "2026-10-24 23:00",
                &["25 02:30 CEST", "26 02:30 CET"],
            ),
            (
                "daily interval across fall back",
                interval(1440, &[], None),
                "2026-10-24 12:00",
                &["25 00:00 CEST", "26 00:00 CET", "27 00:00 CET"],
            ),
            (
                "daily interval across spring forward",
                interval(1440, &[], None),
                "2026-03-28 12:00",
                &["29 00:00 CET", "30 00:00 CEST", "31 00:00 CEST"],
            ),
            (
                "six-hour interval on the fall-back day",
                interval(360, &[], None),
                "2026-10-24 23:00",
                &[
                    "25 00:00 CEST",
                    "25 06:00 CET",
                    "25 12:00 CET",
                    "25 18:00 CET",
                    "26 00:00 CET",
                ],
            ),
            (
                "six-hour interval on the spring-forward day",
                interval(360, &[], None),
                "2026-03-28 23:00",
                &[
                    "29 00:00 CET",
                    "29 06:00 CEST",
                    "29 12:00 CEST",
                    "29 18:00 CEST",
                    "30 00:00 CEST",
                ],
            ),
            (
                "windowed interval is back on slot the morning after",
                interval(120, &[], Some((8, 18))),
                "2026-10-24 17:00",
                &[
                    "25 08:00 CET",
                    "25 10:00 CET",
                    "25 12:00 CET",
                    "25 14:00 CET",
                    "25 16:00 CET",
                    "26 08:00 CET",
                    "26 10:00 CET",
                ],
            ),
            (
                "short interval fires through both repeated hours",
                interval(30, &[], None),
                "2026-10-25 01:30",
                &[
                    "25 02:00 CEST",
                    "25 02:30 CEST",
                    "25 02:00 CET",
                    "25 02:30 CET",
                    "25 03:00 CET",
                ],
            ),
            (
                "long interval fires once in the repeated hour",
                interval(120, &[], None),
                "2026-10-25 01:00",
                &["25 02:00 CEST", "25 04:00 CET"],
            ),
            (
                "hourly interval does not double fire after the gap",
                interval(60, &[], None),
                "2026-03-29 01:00",
                &["29 03:00 CEST", "29 04:00 CEST"],
            ),
        ]);
    }

    #[test]
    fn in_window_helper() {
        assert!(in_window(t(10, 0), None, None));
        assert!(in_window(t(10, 0), Some(t(9, 0)), Some(t(11, 0))));
        assert!(!in_window(t(8, 0), Some(t(9, 0)), Some(t(11, 0))));
        // Wraps midnight 22:00–02:00:
        assert!(in_window(t(23, 0), Some(t(22, 0)), Some(t(2, 0))));
        assert!(in_window(t(1, 0), Some(t(22, 0)), Some(t(2, 0))));
        assert!(!in_window(t(10, 0), Some(t(22, 0)), Some(t(2, 0))));
    }

    #[test]
    fn interval_with_no_slot_in_window_never_fires() {
        // every 12h has slots 00:00 and 12:00; neither is in 08:00-10:00.
        let trig = interval(12 * 60, &[], Some((8, 10)));
        assert!(!trig.has_slot_in_window());
        assert_eq!(trig.next_fire_after(berlin("2026-05-28 06:00")), None);

        assert!(interval(2 * 60, &[], Some((8, 10))).has_slot_in_window());
    }
}
