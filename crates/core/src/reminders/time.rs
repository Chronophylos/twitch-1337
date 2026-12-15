//! Checked chat and tool time parsing for one-shot Reminders.

use jiff::{
    SignedDuration, Timestamp, ToSpan,
    civil::{Date, DateTime, Time},
    tz::AmbiguousOffset,
};

use crate::{
    alerts::weekday_de,
    util::{BERLIN, to_berlin},
};

/// Reserved starters never silently fall back; `--` makes the remainder literal.
pub(crate) fn parse_schedule(input: &str, now: Timestamp) -> Option<(Option<Timestamp>, &str)> {
    let (first, rest) = token(input)?;
    if first == "--" {
        return Some((None, rest));
    }
    let day = first.to_lowercase();
    let reserved = matches!(
        day.as_str(),
        "in" | "morgen"
            | "übermorgen"
            | "montag"
            | "dienstag"
            | "mittwoch"
            | "donnerstag"
            | "freitag"
            | "samstag"
            | "sonntag"
    ) || first.starts_with(char::is_numeric) && first.contains([':', '.', '-', '/']);
    if reserved {
        parse_when(input, now).map(|(due, note)| (Some(due), note))
    } else {
        Some((None, input))
    }
}

/// Parse the leading when expression, retaining the note's original text.
pub(crate) fn parse_when(input: &str, now: Timestamp) -> Option<(Timestamp, &str)> {
    let (first, rest) = token(input)?;
    let today = to_berlin(now).date();
    let (due, rest) = if first.eq_ignore_ascii_case("in") {
        let (duration, rest) = token(rest)?;
        let seconds = duration_seconds(duration)?;
        (
            now.checked_add(SignedDuration::from_secs(seconds)).ok()?,
            rest,
        )
    } else if first.contains(':') {
        let time = clock(first)?;
        let due = next_local(today.at(time.hour(), time.minute(), 0, 0), now).or_else(|| {
            next_local(
                today
                    .checked_add(1.days())
                    .ok()?
                    .at(time.hour(), time.minute(), 0, 0),
                now,
            )
        })?;
        (due, rest)
    } else {
        let (time, rest) = optional_clock(rest)?;
        let at = |date: Date| next_local(date.at(time.hour(), time.minute(), 0, 0), now);
        let day = first.to_lowercase();
        let due = match day.as_str() {
            "morgen" => at(today.checked_add(1.days()).ok()?)?,
            "übermorgen" => at(today.checked_add(2.days()).ok()?)?,
            "montag" | "dienstag" | "mittwoch" | "donnerstag" | "freitag" | "samstag"
            | "sonntag" => {
                let mut found = None;
                for offset in 0..=7 {
                    let date = today.checked_add(offset.days()).ok()?;
                    if weekday_de(date.weekday()).eq_ignore_ascii_case(first)
                        && let Some(due) = at(date)
                    {
                        found = Some(due);
                        break;
                    }
                }
                found?
            }
            _ => {
                let (date, fixed_year) = calendar_date(first, today.year())?;
                match at(date) {
                    Some(due) => due,
                    None if !fixed_year => {
                        at(
                            Date::new(today.year().checked_add(1)?, date.month(), date.day())
                                .ok()?,
                        )?
                    }
                    None => return None,
                }
            }
        };
        (due, rest)
    };
    minimum(due, now).map(|due| (due, rest))
}

/// Parse a strict Berlin `YYYY-MM-DD HH:MM` tool argument.
pub(crate) fn parse_local(input: &str, now: Timestamp) -> Option<Timestamp> {
    let bytes = input.as_bytes();
    if bytes.len() != 16
        || !input.is_ascii()
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let date = Date::new(
        input[..4].parse().ok()?,
        input[5..7].parse().ok()?,
        input[8..10].parse().ok()?,
    )
    .ok()?;
    let time = clock(&input[11..])?;
    minimum(
        next_local(date.at(time.hour(), time.minute(), 0, 0), now)?,
        now,
    )
}

fn token(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start_matches(char::is_whitespace);
    if input.is_empty() {
        return None;
    }
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    Some((
        &input[..end],
        input[end..].trim_start_matches(char::is_whitespace),
    ))
}

fn duration_seconds(input: &str) -> Option<i64> {
    let mut total = 0_i64;
    let mut number = None::<i64>;
    for byte in input.bytes() {
        if byte.is_ascii_digit() {
            number = Some(
                number
                    .unwrap_or(0)
                    .checked_mul(10)?
                    .checked_add(i64::from(byte - b'0'))?,
            );
        } else {
            let factor = match byte {
                b's' => 1,
                b'm' => 60,
                b'h' => 3600,
                b'd' => 86_400,
                _ => return None,
            };
            total = total.checked_add(number.take()?.checked_mul(factor)?)?;
        }
    }
    (number.is_none() && total > 0).then_some(total)
}

fn clock(input: &str) -> Option<Time> {
    let bytes = input.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[..2].iter().all(u8::is_ascii_digit)
        || !bytes[3..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    Time::new(input[..2].parse().ok()?, input[3..].parse().ok()?, 0, 0).ok()
}

fn optional_clock(input: &str) -> Option<(Time, &str)> {
    if let Some((next, rest)) = token(input)
        && next.starts_with(char::is_numeric)
        && next.contains(':')
    {
        return Some((clock(next)?, rest));
    }
    Some((Time::new(9, 0, 0, 0).ok()?, input))
}

fn calendar_date(input: &str, year: i16) -> Option<(Date, bool)> {
    let bytes = input.as_bytes();
    if !input.is_ascii()
        || !matches!(bytes.len(), 6 | 10)
        || bytes[2] != b'.'
        || bytes[5] != b'.'
        || !bytes[..2].iter().all(u8::is_ascii_digit)
        || !bytes[3..5].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let fixed = bytes.len() == 10;
    let year = if fixed {
        if !bytes[6..].iter().all(u8::is_ascii_digit) {
            return None;
        }
        input[6..].parse().ok()?
    } else {
        year
    };
    Some((
        Date::new(year, input[3..5].parse().ok()?, input[..2].parse().ok()?).ok()?,
        fixed,
    ))
}

/// Gaps use the before offset; folds choose the first occurrence still ahead.
fn next_local(local: DateTime, now: Timestamp) -> Option<Timestamp> {
    let at = |offset: jiff::tz::Offset| offset.to_timestamp(local).ok().filter(|due| *due > now);
    match BERLIN.to_ambiguous_timestamp(local).offset() {
        AmbiguousOffset::Unambiguous { offset } => at(offset),
        AmbiguousOffset::Gap { before, .. } => at(before),
        AmbiguousOffset::Fold { before, after } => match (at(before), at(after)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        },
    }
}

fn minimum(due: Timestamp, now: Timestamp) -> Option<Timestamp> {
    (due - now >= SignedDuration::from_secs(60)).then_some(due)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optional_schedule_reserves_invalid_intent_and_preserves_literal_notes() {
        let now = "2026-12-15T11:00:00Z".parse().unwrap();
        for input in [
            "in 2x Wasser",
            "morgen 25:00 Wasser",
            "25:00 Wasser",
            "32.12. Wasser",
            "2026-12-99 Wasser",
        ] {
            assert!(parse_schedule(input, now).is_none(), "{input}");
        }
        for input in ["Wasser trinken", "-- morgen Wasser", "-- in 2x Wasser"] {
            let (due, note) = parse_schedule(input, now).unwrap();
            assert!(due.is_none());
            assert_eq!(note, input.strip_prefix("-- ").unwrap_or(input));
        }
        for input in [
            "in 2m Wasser",
            "morgen Wasser",
            "16.12. Wasser",
            "16.12.2026 Wasser",
            "18:00 Wasser",
        ] {
            let (due, text) = parse_schedule(input, now).unwrap();
            assert!(due.is_some());
            assert_eq!(text, "Wasser");
        }
    }

    fn ts(value: &str) -> Timestamp {
        value.parse().unwrap()
    }

    #[test]
    fn remind_when_table() {
        let now = ts("2026-12-15T11:00:00Z");
        for (input, expected) in [
            ("in 2h30m", "2026-12-15T13:30:00Z"),
            ("in 1d12h", "2026-12-16T23:00:00Z"),
            ("in 8d", "2026-12-23T11:00:00Z"),
            ("18:00", "2026-12-15T17:00:00Z"),
            ("11:00", "2026-12-16T10:00:00Z"),
            ("morgen", "2026-12-16T08:00:00Z"),
            ("MORGEN 10:00", "2026-12-16T09:00:00Z"),
            ("Übermorgen", "2026-12-17T08:00:00Z"),
            ("übermorgen 10:00", "2026-12-17T09:00:00Z"),
            ("montag", "2026-12-21T08:00:00Z"),
            ("dienstag 13:00", "2026-12-15T12:00:00Z"),
            ("dienstag 11:00", "2026-12-22T10:00:00Z"),
            ("mittwoch", "2026-12-16T08:00:00Z"),
            ("donnerstag", "2026-12-17T08:00:00Z"),
            ("freitag", "2026-12-18T08:00:00Z"),
            ("samstag", "2026-12-19T08:00:00Z"),
            ("sonntag", "2026-12-20T08:00:00Z"),
            ("14.12.", "2027-12-14T08:00:00Z"),
            ("16.12.2026", "2026-12-16T08:00:00Z"),
        ] {
            let text = format!("{input} MiXeD  note 🦀");
            assert_eq!(
                parse_when(&text, now),
                Some((ts(expected), "MiXeD  note 🦀")),
                "{input}"
            );
        }
    }

    #[test]
    fn remind_invalid_when() {
        let now = ts("2026-12-15T11:00:00Z");
        for input in [
            "",
            "in",
            "in 2",
            "in -2h",
            "in 0s",
            "in 1x",
            "in h",
            "in 1h2",
            "in 9999999999999999999999999d",
            "in 9223372036854775807s",
            "in 9223372036854775807d",
            "in 1.5h",
            "25:00",
            "12:60",
            "1:00",
            "12:0",
            "12:00:00",
            "morgen 25:00 note",
            "morgen 9:00 note",
            "31.02.",
            "29.02.2027",
            "14.12.2026",
            "16.12.26",
            "1.12.",
            "nächsten montag",
            "heute",
            "in 2H",
            "morgen １２:００",
        ] {
            assert_eq!(parse_when(input, now), None, "{input}");
        }
    }

    #[test]
    fn remind_year_rollover_and_note_tokens() {
        let now = ts("2026-12-31T11:00:00Z");
        assert_eq!(
            parse_when("morgen Note", now),
            Some((ts("2027-01-01T08:00:00Z"), "Note"))
        );
        assert_eq!(
            parse_when("übermorgen Note", now),
            Some((ts("2027-01-02T08:00:00Z"), "Note"))
        );
        assert_eq!(
            parse_when("01.01. Note", now),
            Some((ts("2027-01-01T08:00:00Z"), "Note"))
        );
        assert_eq!(
            parse_when("in 1h 30m text", now),
            Some((ts("2026-12-31T12:00:00Z"), "30m text"))
        );
    }

    #[test]
    fn remind_dst_candidates() {
        for (now, expected) in [
            ("2026-03-29T00:00:00Z", "2026-03-29T01:30:00Z"),
            ("2026-10-25T00:00:00Z", "2026-10-25T00:30:00Z"),
            ("2026-10-25T00:45:00Z", "2026-10-25T01:30:00Z"),
        ] {
            assert_eq!(
                parse_when("02:30 note", ts(now)),
                Some((ts(expected), "note"))
            );
            let date = &now[..10];
            assert_eq!(
                parse_local(&format!("{date} 02:30"), ts(now)),
                Some(ts(expected))
            );
        }
        for (now, elapsed, civil) in [
            (
                "2026-03-28T08:00:00Z",
                "2026-03-29T08:00:00Z",
                "2026-03-29T07:00:00Z",
            ),
            (
                "2026-10-24T07:00:00Z",
                "2026-10-25T07:00:00Z",
                "2026-10-25T08:00:00Z",
            ),
        ] {
            assert_eq!(parse_when("in 1d", ts(now)).unwrap().0, ts(elapsed));
            assert_eq!(parse_when("morgen", ts(now)).unwrap().0, ts(civil));
        }
    }

    #[test]
    fn remind_minimum_after_occurrence_selection() {
        let now = ts("2026-12-15T11:00:30Z");
        assert_eq!(parse_when("12:01 note", now), None);
        assert_eq!(parse_when("dienstag 12:01 note", now), None);
        assert_eq!(parse_when("15.12. 12:01 note", now), None);
        assert_eq!(parse_local("2026-12-15 12:01", now), None);
        assert!(parse_when("in 59s", now).is_none());
        assert_eq!(
            parse_when("in 60s", now).unwrap().0,
            ts("2026-12-15T11:01:30Z")
        );
        let fractional = ts("2026-12-15T11:00:00.000000001Z");
        assert!(parse_when("12:01", fractional).is_none());
        assert_eq!(
            parse_when("in 60s", fractional).unwrap().0,
            ts("2026-12-15T11:01:00.000000001Z")
        );
        // A first fold occurrence 30 seconds ahead must not select the second one.
        assert!(parse_when("02:30", ts("2026-10-25T00:29:30Z")).is_none());
    }

    #[test]
    fn remind_tool_strict_format() {
        let now = ts("2026-12-15T11:00:00Z");
        assert_eq!(
            parse_local("2026-12-16 09:00", now),
            Some(ts("2026-12-16T08:00:00Z"))
        );
        for input in [
            "2026-12-14 09:00",
            "2027-02-29 09:00",
            "2026-12-16 25:00",
            "2026-12-16T09:00",
            "2026-12-16 9:00",
            "2026-12-16 09:00:00",
            " 2026-12-16 09:00",
            "2026-12-16 09:00 ",
            "2026-1-16 09:00",
            "2026-12-16 09:00Z",
            "morgen",
            "２０２６-12-16 09:00",
            "2026-12-16 09:é",
            "9999-12-31 23:59",
        ] {
            assert_eq!(parse_local(input, now), None, "{input}");
        }
    }

    #[test]
    fn remind_timestamp_boundaries() {
        for input in [
            "in 60s",
            "23:59",
            "morgen",
            "übermorgen",
            "montag",
            "31.12.",
        ] {
            assert_eq!(parse_when(input, Timestamp::MAX), None, "{input}");
        }
        assert_eq!(parse_local("9999-12-31 23:59", Timestamp::MAX), None);
        assert_eq!(
            parse_when("in 60s", Timestamp::MIN).unwrap().0,
            Timestamp::MIN
                .checked_add(SignedDuration::from_secs(60))
                .unwrap()
        );
        assert_eq!(
            parse_local("0000-01-01 09:00", Timestamp::MIN),
            next_local(Date::new(0, 1, 1).unwrap().at(9, 0, 0, 0), Timestamp::MIN)
        );
    }
}
