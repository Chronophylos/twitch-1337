use jiff::{
    SignedDuration, ZonedDateTime,
    civil::{Date, Time},
};
use serde::{Deserialize, Serialize};

use super::trigger::Trigger;
use crate::{settings::FieldError, util::BERLIN};

/// A single recurring chat schedule. Stored verbatim in `settings.ron`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub name: String,
    pub message: String,
    pub trigger: Trigger,
    #[serde(default)]
    pub start_date: Option<Date>,
    #[serde(default)]
    pub end_date: Option<Date>,
    pub enabled: bool,
    /// Ping fired as a second message right after `message`. Respects the
    /// ping's cooldown; a missing ping is skipped at fire time.
    #[serde(default)]
    pub ping: Option<String>,
}

impl Schedule {
    /// Field-level validation. Caller composes errors under a prefix
    /// like `schedules[3]`. Returns the prefixed errors directly so the
    /// caller can concat them.
    pub fn validate(&self, prefix: &str) -> Vec<FieldError> {
        let mut errs = Vec::new();
        if self.name.trim().is_empty() {
            errs.push(FieldError {
                field: format!("{prefix}.name"),
                message: "must not be blank".into(),
            });
        }
        // Charset (URL-reserved, whitespace, quotes, control chars).
        let bad: Vec<char> = self
            .name
            .chars()
            .filter(|c| {
                matches!(
                    c,
                    '/' | '?' | '#' | '%' | '&' | '+' | '=' | ' ' | '\'' | '"'
                ) || c.is_control()
            })
            .collect();
        if !bad.is_empty() {
            errs.push(FieldError {
                field: format!("{prefix}.name"),
                message: format!(
                    "must not contain spaces, quotes, control characters or any of / ? # % & + = (found {bad:?})"
                ),
            });
        }
        if self.message.trim().is_empty() {
            errs.push(FieldError {
                field: format!("{prefix}.message"),
                message: "must not be blank".into(),
            });
        }
        if self.message.chars().any(char::is_control) {
            errs.push(FieldError {
                field: format!("{prefix}.message"),
                message: "must not contain control characters".into(),
            });
        }
        match &self.trigger {
            Trigger::Interval {
                every,
                active_from,
                active_to,
                ..
            } => {
                if every.as_secs() < 60 {
                    errs.push(FieldError {
                        field: format!("{prefix}.trigger.every"),
                        message: "must be at least 1 minute".into(),
                    });
                }
                match (active_from, active_to) {
                    (Some(_), None) => errs.push(FieldError {
                        field: format!("{prefix}.trigger.active_to"),
                        message: "must be set too, or leave both times empty".into(),
                    }),
                    (None, Some(_)) => errs.push(FieldError {
                        field: format!("{prefix}.trigger.active_from"),
                        message: "must be set too, or leave both times empty".into(),
                    }),
                    _ => {}
                }
            }
            Trigger::Calendar { .. } => {}
        }
        if let (Some(s), Some(e)) = (self.start_date, self.end_date)
            && e < s
        {
            errs.push(FieldError {
                field: format!("{prefix}.end_date"),
                message: format!("must not be before the first day ({s})"),
            });
        }
        errs
    }

    /// Next fire instant honoring `start_date` (skip-before) and
    /// `end_date` (returns `None` past it). `start_date` and `end_date`
    /// are Berlin-local full-day inclusive: `end_date` is included
    /// through 23:59:59 Berlin. Also `None` when a user-entered date or the
    /// next slot lies outside jiff's supported range (the schedule can never
    /// fire there); an unrepresentable `end_date` imposes no bound.
    pub fn next_active_fire(&self, now: ZonedDateTime) -> Option<ZonedDateTime> {
        let mut anchor = now;
        if let Some(start) = self.start_date {
            let start_dt = start
                .to_datetime(Time::MIN)
                .to_zoned_datetime(BERLIN.clone())
                .ok()?;
            if anchor < start_dt {
                anchor = start_dt - SignedDuration::from_secs(1);
            }
        }
        let next = self.trigger.next_fire_after(anchor)?;
        if let Some(end) = self.end_date
            && let Ok(end_dt) = end.at(23, 59, 59, 0).to_zoned_datetime(BERLIN.clone())
            && next > end_dt
        {
            return None;
        }
        Some(next)
    }
}

#[cfg(test)]
mod validate_tests {
    use std::time::Duration;

    use super::*;
    use crate::schedule::WeekdaySet;

    fn ok() -> Schedule {
        Schedule {
            ping: None,
            name: "noon".into(),
            message: "hi".into(),
            trigger: Trigger::Interval {
                every: Duration::from_secs(3600),
                days: WeekdaySet::default(),
                active_from: None,
                active_to: None,
            },
            start_date: None,
            end_date: None,
            enabled: true,
        }
    }

    #[test]
    fn validate_flags_the_offending_field() {
        type Edit = fn(&mut Schedule);
        fn interval(every: u64, active_from: Option<jiff::civil::Time>) -> Trigger {
            Trigger::Interval {
                every: Duration::from_secs(every),
                days: WeekdaySet::default(),
                active_from,
                active_to: None,
            }
        }
        assert!(ok().validate("schedules[0]").is_empty());
        let cases: [(&str, Edit); 4] = [
            ("schedules[0].name", |s| s.name = "  ".into()),
            ("schedules[0].trigger.every", |s| {
                s.trigger = interval(30, None);
            }),
            ("schedules[0].trigger.active_to", |s| {
                s.trigger = interval(3600, Some(jiff::civil::time(8, 0, 0, 0)));
            }),
            ("schedules[0].end_date", |s| {
                s.start_date = Some(jiff::civil::date(2026, 6, 1));
                s.end_date = Some(jiff::civil::date(2026, 5, 1));
            }),
        ];
        for (field, edit) in cases {
            let mut s = ok();
            edit(&mut s);
            let errs = s.validate("schedules[0]");
            assert!(errs.iter().any(|e| e.field == field), "{field}: {errs:?}");
        }
    }
}

#[cfg(test)]
mod next_active_fire_tests {
    use super::*;
    use crate::schedule::WeekdaySet;

    fn now_berlin(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> ZonedDateTime {
        jiff::civil::date(y, mo, d)
            .at(h, mi, 0, 0)
            .to_zoned_datetime(BERLIN.clone())
            .expect("valid")
    }

    fn daily_at(h: i8, m: i8) -> Schedule {
        Schedule {
            ping: None,
            name: "x".into(),
            message: "y".into(),
            trigger: Trigger::Calendar {
                days: WeekdaySet::default(),
                at: jiff::civil::time(h, m, 0, 0),
            },
            start_date: None,
            end_date: None,
            enabled: true,
        }
    }

    #[test]
    fn fires_only_between_start_and_end_date() {
        use jiff::civil::date;
        for (label, start_date, end_date, now, expected) in [
            (
                "before the start date",
                Some(date(2026, 6, 1)),
                None,
                now_berlin(2026, 5, 28, 9, 0),
                Some(now_berlin(2026, 6, 1, 9, 0)),
            ),
            (
                "after the last slot of the end date",
                None,
                Some(date(2026, 5, 28)),
                now_berlin(2026, 5, 28, 23, 30),
                None,
            ),
            (
                "the end date itself still counts",
                None,
                Some(date(2026, 5, 28)),
                now_berlin(2026, 5, 28, 8, 0),
                Some(now_berlin(2026, 5, 28, 9, 0)),
            ),
        ] {
            let s = Schedule {
                start_date,
                end_date,
                ..daily_at(9, 0)
            };
            assert_eq!(s.next_active_fire(now), expected, "{label}");
        }
    }
}
