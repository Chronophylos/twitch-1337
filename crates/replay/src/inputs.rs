//! Everything read from the data dir. Nothing here writes: `MemoryStore::open`
//! would create files, so SOUL and the Watchlist are read directly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aws_lc_rs::digest;
use eyre::{Result, WrapErr as _, bail, ensure};
use jiff::civil::{Date, Time};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use twitch_1337_core::ai::memory::{Caps, FileKind, MemoryFile, frontmatter};
use twitch_1337_core::ai::proactive::eligibility::{Message, ReplyTo, is_candidate};
use twitch_1337_core::ai::proactive::{Author, Line};
use twitch_1337_core::config::Configuration;
use twitch_1337_core::settings::{FileAuditLog, Settings, SettingsStore};
use twitch_1337_core::twitch::clanker::should_flag_usage;
use twitch_1337_core::util::BERLIN;

use crate::InputArgs;

/// Lines can be recorded a little late: Aurora's own ones carry the time from
/// before the send.
const JITTER: SignedDuration = SignedDuration::from_mins(5);

/// Where a line is in the Transcripts.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Position {
    pub date: Date,
    /// From 1.
    pub line: usize,
}

pub struct Entry {
    pub line: Arc<Line>,
    pub is_candidate: bool,
    pub position: Position,
}

/// Proves that a Transcript is still the one a run was made from.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Source {
    pub date: Date,
    pub sha256: String,
    pub lines: usize,
}

#[derive(Default)]
pub struct Chat {
    /// In the order they were recorded.
    pub entries: Vec<Entry>,
    pub sources: Vec<Source>,
    /// What the person at the terminal should know.
    pub notes: Vec<String>,
}

const WATCHLIST_LEFT_OUT: &str =
    "The Watchlist is damaged or over its limit, so it is left out as in the bot.";

pub struct Inputs {
    data_dir: PathBuf,
    pub config: Configuration,
    pub settings: Settings,
    pub soul: String,
    pub watchlist: Option<String>,
    /// For [`Chat::notes`].
    watchlist_note: Option<String>,
    /// When one Transcript ends and the next begins.
    pub ritual_at: Time,
}

impl Inputs {
    pub fn load(args: &InputArgs) -> Result<Self> {
        let path = args
            .config
            .clone()
            .unwrap_or_else(|| args.data_dir.join("config.toml"));
        // Never the errors themselves: they quote values, and a key or a URL
        // with a password can be in the wrong place.
        let text = read(&path)?;
        let config: Configuration = toml::from_str(&text).map_err(|error| {
            let start = error.span().map_or(0, |span| span.start);
            let line = text.bytes().take(start).filter(|b| *b == b'\n').count() + 1;
            eyre::eyre!("{}, line {line}: not readable", path.display())
        })?;

        // Opening only reads. The audit log is written on a save, never here.
        let audit = Arc::new(FileAuditLog::new("/dev/null"));
        let (_, settings) = SettingsStore::open(&args.data_dir, audit, &config.twitch.channel)
            .map_err(|error| {
                let path = args.data_dir.join("settings.ron");
                let place = error
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<ron::error::SpannedError>());
                match place {
                    Some(place) => eyre::eyre!(
                        "{}, line {}: not readable",
                        path.display(),
                        place.span.start.line
                    ),
                    None => eyre::eyre!(
                        "{} is not readable or has an invalid setting. The bot's log names it at the start",
                        path.display()
                    ),
                }
            })?;
        let settings = Settings::clone(&settings.load());
        let ritual_at =
            Time::strptime("%H:%M", &settings.ai.dreamer.run_at).wrap_err("ai.dreamer.run_at")?;

        let memories = args.data_dir.join("memories");
        let soul_path = memories.join(FileKind::Soul.relative_path());
        let (_, soul) = frontmatter::parse(&read(&soul_path)?).wrap_err("parse SOUL.md")?;
        let kind = FileKind::watchlist();
        let path = memories.join(kind.relative_path());
        let mut watchlist = None;
        let mut watchlist_note = None;
        if path.exists() {
            let bytes =
                std::fs::read(&path).wrap_err_with(|| format!("read {}", path.display()))?;
            // Strictly, like the bot.
            let text = std::str::from_utf8(&bytes).map_err(eyre::Report::from);
            let parsed = text.and_then(|text| Ok(frontmatter::parse(text)?));
            let usable = parsed.and_then(|(frontmatter, body)| {
                let file = MemoryFile {
                    kind,
                    frontmatter,
                    body,
                };
                file.into_watchlist(&Caps::from_settings(&settings))
            });
            match usable {
                Ok(file) => watchlist = file.map(|file| file.body),
                // Not the error, it can quote the note.
                Err(_quoting) => watchlist_note = Some(WATCHLIST_LEFT_OUT.to_owned()),
            }
        }
        Ok(Self {
            data_dir: args.data_dir.clone(),
            config,
            settings,
            soul,
            watchlist,
            watchlist_note,
            ritual_at,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Read the Transcripts of `dates`. Days without one are noted.
    pub fn chat(&self, dates: impl IntoIterator<Item = Date>) -> Result<Chat> {
        let mut chat = Chat {
            notes: self.watchlist_note.iter().cloned().collect(),
            ..Chat::default()
        };
        for date in dates {
            let path = self
                .data_dir
                .join(format!("memories/transcripts/{date}.md"));
            if path.exists() {
                self.read_day(&mut chat, date, &read(&path)?)?;
            } else {
                chat.notes.push(format!("{date}: no Transcript."));
            }
        }
        ensure!(!chat.sources.is_empty(), "no Transcript in this range");
        Ok(chat)
    }

    fn read_day(&self, chat: &mut Chat, date: Date, text: &str) -> Result<()> {
        // A Transcript runs from one Ritual to the next, not from midnight.
        let start = berlin(date, self.ritual_at)?;
        let end = berlin(date.tomorrow()?, self.ritual_at)?;
        let last = chat.entries.last().map(|entry| entry.line.at);
        let mut floor = last.map_or(start, |last| last.max(start)) - JITTER;
        let (mut lines, mut unreadable) = (0, 0);
        for (index, raw) in text.lines().enumerate() {
            lines = index + 1;
            let Some((time, login, user_id, text)) = split_line(raw) else {
                unreadable += 1;
                continue;
            };
            let Some(at) = place(time, floor) else {
                unreadable += 1;
                continue;
            };
            floor = floor.max(at - JITTER);
            let line = Line {
                at,
                message_id: None,
                author: self.author(login, user_id),
                login: login.to_owned(),
                display_name: login.to_owned(),
                text: text.to_owned(),
            };
            chat.entries.push(Entry {
                is_candidate: self.is_candidate(&line),
                line: Arc::new(line),
                position: Position { date, line: lines },
            });
        }
        if unreadable > 0 {
            chat.notes.push(format!(
                "{date}: {unreadable} lines not readable, left out."
            ));
        }
        if floor > end {
            chat.notes.push(format!(
                "{date}: holds more than one day, so its dates can be wrong."
            ));
        }
        chat.sources.push(Source {
            date,
            sha256: sha256(text.as_bytes()),
            lines,
        });
        Ok(())
    }

    /// Logins Aurora and Grok speak with. Without a Mouth it is the bot's own.
    fn agents(&self) -> [(&str, Author); 2] {
        let twitch = &self.config.twitch;
        let mouths = &twitch.mouths;
        [
            (&mouths.aurora, Author::Aurora),
            (&mouths.grok, Author::Grok),
        ]
        .map(|(mouth, author)| {
            let login = mouth.as_ref().map_or(&twitch.username, |m| &m.username);
            (login.as_str(), author)
        })
    }

    fn author(&self, login: &str, user_id: Option<&str>) -> Author {
        self.agents()
            .into_iter()
            .find(|(agent, _)| agent.eq_ignore_ascii_case(login))
            .map_or_else(
                || Author::Chatter {
                    user_id: user_id.map(str::to_owned),
                },
                |(_, author)| author,
            )
    }

    fn is_candidate(&self, line: &Line) -> bool {
        let Author::Chatter { user_id } = &line.author else {
            return false;
        };
        let mention = line
            .text
            .split_whitespace()
            .next()
            .and_then(|word| word.strip_prefix('@'));
        let reply_to = match mention {
            None => ReplyTo::Nobody,
            Some(name)
                if self
                    .agents()
                    .iter()
                    .any(|(a, _)| a.eq_ignore_ascii_case(name)) =>
            {
                ReplyTo::Agent
            }
            Some(_) => ReplyTo::Someone,
        };
        is_candidate(&Message {
            text: &line.text,
            reply_to,
            own_account: false,
            known_bot: should_flag_usage(
                &line.login,
                user_id.as_deref().unwrap_or_default(),
                &self.config.twitch.username,
                &self.settings.twitch.emote_usage_deny_list,
            ),
        })
    }
}

fn read(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).wrap_err_with(|| format!("read {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(digest::digest(&digest::SHA256, bytes))
}

pub fn dates(from: Date, to: Option<Date>) -> Result<Vec<Date>> {
    let to = to.unwrap_or(from);
    if to < from {
        bail!("--to is before --from");
    }
    Ok(from
        .series(jiff::Span::new().days(1))
        .take_while(|d| *d <= to)
        .collect())
}

fn berlin(date: Date, time: Time) -> Result<Timestamp> {
    Ok(BERLIN
        .to_ambiguous_timestamp(date.to_datetime(time))
        .earlier()?)
}

/// `HH:MM:SS  login#id: text`, see `ai::memory::transcript`.
fn split_line(raw: &str) -> Option<(Time, &str, Option<&str>, &str)> {
    let (time, rest) = raw.split_once("  ")?;
    let time = Time::strptime("%H:%M:%S", time).ok()?;
    let (who, text) = rest.split_once(": ")?;
    let (login, user_id) = match who.split_once('#') {
        Some((login, id)) => (login, Some(id)),
        None => (who, None),
    };
    Some((time, login, user_id, text))
}

/// The first moment from `floor` on when Berlin's clocks show `time`. Lines
/// have no date, so this finds midnight and the hour that happens twice.
fn place(time: Time, floor: Timestamp) -> Option<Timestamp> {
    let today = twitch_1337_core::util::to_berlin(floor).date();
    [Some(today), today.tomorrow().ok()]
        .into_iter()
        .flatten()
        .flat_map(|date| {
            let at = BERLIN.to_ambiguous_timestamp(date.to_datetime(time));
            [at.earlier().ok(), at.later().ok()]
        })
        .flatten()
        .filter(|at| *at >= floor)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quiet night, a late record on both sides of midnight, and both
    /// clock changes.
    #[test]
    fn times_get_the_right_date() {
        let cases: [(&str, &[(&str, &str)]); 5] = [
            (
                "2026-12-29T03:00:00Z",
                &[
                    ("05:00:00", "2026-12-29T04:00:00Z"),
                    ("22:00:00", "2026-12-29T21:00:00Z"),
                    ("03:59:59", "2026-12-30T02:59:59Z"),
                ],
            ),
            (
                "2026-12-29T22:59:00Z",
                &[
                    ("00:00:01", "2026-12-29T23:00:01Z"),
                    ("23:59:58", "2026-12-29T22:59:58Z"),
                    ("00:00:03", "2026-12-29T23:00:03Z"),
                ],
            ),
            // Recorded late, not a day later.
            (
                "2026-12-29T12:00:00Z",
                &[
                    ("13:00:10", "2026-12-29T12:00:10Z"),
                    ("13:00:04", "2026-12-29T12:00:04Z"),
                ],
            ),
            (
                "2026-10-25T00:00:00Z",
                &[
                    ("02:50:00", "2026-10-25T00:50:00Z"),
                    ("02:10:00", "2026-10-25T01:10:00Z"),
                    ("03:00:00", "2026-10-25T02:00:00Z"),
                ],
            ),
            (
                "2027-03-28T00:30:00Z",
                &[
                    ("01:59:59", "2027-03-28T00:59:59Z"),
                    ("03:00:00", "2027-03-28T01:00:00Z"),
                ],
            ),
        ];
        for (start, lines) in cases {
            let mut floor = start.parse::<Timestamp>().unwrap() - JITTER;
            for (time, expected) in lines {
                let at = place(time.parse().unwrap(), floor).unwrap();
                assert_eq!(at, expected.parse().unwrap(), "{time} after {start}");
                floor = floor.max(at - JITTER);
            }
        }
    }
}
