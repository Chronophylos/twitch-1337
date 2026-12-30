//! `$DATA_DIR/aurora_daily.ron`: how many proactive messages one Berlin day
//! has had. It is saved before a message goes out, so a crash can lose one
//! message but never allow one more.
//!
//! A damaged file is set aside (ADR-0024). Unlike other files it does not start
//! empty then, because that would allow a full day's messages again: the
//! current day counts as used up. So does a date more than one day ahead, which
//! a wrong clock once wrote and which would keep Aurora silent until then.

use std::path::{Path, PathBuf};

use eyre::{Result, eyre};
use jiff::Timestamp;

use super::DayCount;
use crate::util::persist::{AtomicPersistError, atomic_save_ron_async, load_or_refuse, set_aside};
use crate::util::to_berlin;

const FILE_NAME: &str = "aurora_daily.ron";

pub struct DailyFile(PathBuf);

impl DailyFile {
    /// `None` without a count. Fails only when a damaged file cannot be set
    /// aside; the caller must then stop, or the next save would overwrite it.
    pub async fn open(data_dir: &Path, now: Timestamp) -> Result<(Self, Option<DayCount>)> {
        let file = Self(data_dir.join(FILE_NAME));
        let today = to_berlin(now).date();
        let damage = match load_or_refuse::<DayCount>(&file.0) {
            Ok(None) => return Ok((file, None)),
            Ok(Some(day)) if day.date <= today.saturating_add(jiff::Span::new().days(1)) => {
                return Ok((file, Some(day)));
            }
            Ok(Some(day)) => eyre!("its date {} is in the future", day.date),
            Err(error) => error,
        };
        set_aside(&file.0, damage)?;
        let used_up = DayCount {
            date: today,
            sent: u32::MAX,
        };
        // Or the next restart would find no file and start at 0.
        if let Err(error) = file.save(used_up).await {
            crate::log_handled!(error, error, "aurora_daily.ron save failed");
        }
        Ok((file, Some(used_up)))
    }

    pub async fn save(&self, day: DayCount) -> Result<(), AtomicPersistError> {
        atomic_save_ron_async(&day, &self.0).await
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixtures seed files directly"
)]
mod tests {
    use super::*;

    /// 2026-12-29 in Berlin, one hour before midnight.
    const NOW: &str = "2026-12-29T22:00:00Z";

    #[tokio::test]
    async fn a_damaged_count_uses_up_the_day_also_after_a_restart() {
        // (content, expected date and count, set aside)
        for (content, expected, damaged) in [
            (None, None, false),
            (
                Some(r#"(date:"2026-12-29",sent:3)"#),
                Some(("2026-12-29", 3)),
                false,
            ),
            // The clock was ahead by less than a day.
            (
                Some(r#"(date:"2026-12-30",sent:3)"#),
                Some(("2026-12-30", 3)),
                false,
            ),
            (
                Some(r#"(date:"2026-12-31",sent:3)"#),
                Some(("2026-12-29", u32::MAX)),
                true,
            ),
            (Some("(date:"), Some(("2026-12-29", u32::MAX)), true),
            (Some(""), Some(("2026-12-29", u32::MAX)), true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            if let Some(content) = content {
                std::fs::write(dir.path().join(FILE_NAME), content).unwrap();
            }
            let expected = expected.map(|(date, sent)| DayCount {
                date: date.parse().unwrap(),
                sent,
            });
            for start in 1..=2 {
                let (_, day) = DailyFile::open(dir.path(), NOW.parse().unwrap())
                    .await
                    .unwrap();
                assert_eq!(day, expected, "{content:?}, start {start}");
            }
            let set_aside = std::fs::read_dir(dir.path()).unwrap().filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().contains("quarantine")
            });
            assert_eq!(set_aside.count(), usize::from(damaged), "{content:?}");
        }
    }
}
