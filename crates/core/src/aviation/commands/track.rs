use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eyre::Result;
use jiff::civil::Date;
use tokio::sync::mpsc;
use tracing::debug;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use crate::aviation::{FlightIdentifier, TrackerCommand};
use crate::commands::{
    Command, CommandContext, ExecutionClass,
    reply_emotes::{ReplyEmoteCategory, cooldown_reply, error_reply},
};
use crate::cooldown::PerUserCooldown;
use crate::settings::{Settings, SettingsHandle};
use crate::util::clock::Clock;

/// User-facing wording for this module.
pub mod msg {
    use super::MAX_DAYS_AHEAD;

    pub const USAGE: &str =
        "Benutzung: !track <callsign/hex> [datum] [ping], z.B. !track LH400 2026-12-27 ping";

    pub fn date_out_of_range() -> String {
        format!("Das Datum muss zwischen gestern und in {MAX_DAYS_AHEAD} Tagen liegen")
    }
}

/// A waiting flight holds one of the few tracking slots.
const MAX_DAYS_AHEAD: i64 = 30;

/// `YYYY-MM-DD`, `DD.MM.YYYY` or `DD.MM.`. Without a year it is the next such
/// day, counting yesterday: that flight may still be in the air.
fn parse_date(input: &str, today: Date) -> Option<Date> {
    if let Ok(date) = Date::strptime("%Y-%m-%d", input) {
        return Some(date);
    }
    let mut parts = input.trim_end_matches('.').splitn(3, '.');
    let day = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse().ok()?;
    if let Some(year) = parts.next() {
        return Date::new(year.parse().ok()?, month, day).ok();
    }
    let earliest = today.yesterday().ok()?;
    [earliest.year(), earliest.year() + 1]
        .into_iter()
        .filter_map(|year| Date::new(year, month, day).ok())
        .find(|date| *date >= earliest)
}

/// The arguments after the flight: departure date and `ping`, in any order.
fn parse_options(args: &[String], today: Date) -> Result<(Option<Date>, bool), String> {
    let (mut date, mut ping) = (None, false);
    for arg in args {
        if arg.eq_ignore_ascii_case("ping") {
            ping = true;
        } else if date.is_none()
            && let Some(parsed) = parse_date(arg, today)
        {
            date = Some(parsed);
        } else {
            return Err(msg::USAGE.to_owned());
        }
    }
    let days_ahead = |date: Date| date.duration_since(today).as_hours() / 24;
    if date.is_some_and(|date| !(-1..=MAX_DAYS_AHEAD).contains(&days_ahead(date))) {
        return Err(msg::date_out_of_range());
    }
    Ok((date, ping))
}

fn track_cooldown_duration(s: &Settings) -> Duration {
    Duration::from_secs(s.cooldowns.track)
}

pub struct TrackCommand {
    tracker_tx: mpsc::Sender<TrackerCommand>,
    cooldown: PerUserCooldown,
    clock: Arc<dyn Clock>,
}

impl TrackCommand {
    pub fn new(
        tracker_tx: mpsc::Sender<TrackerCommand>,
        settings: SettingsHandle,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            tracker_tx,
            cooldown: PerUserCooldown::live(settings, track_cooldown_duration),
            clock,
        }
    }
}

#[async_trait]
impl<T, L> Command<T, L> for TrackCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "track"
    }

    fn name(&self) -> &str {
        "!track"
    }

    fn description(&self) -> &str {
        "Flug im Chat live verfolgen, auf Wunsch an einem Abflugdatum (2026-12-27 oder 27.12.). Mit ping wirst du bei Descent und Landung erwähnt"
    }

    fn usage(&self) -> &str {
        "!track <callsign/hex> [datum] [ping]"
    }

    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Inline
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        let Some((input, options)) = ctx.args.split_first() else {
            ctx.sender
                .reply(
                    &ctx.privmsg,
                    error_reply(&ctx.settings, ReplyEmoteCategory::Invalid, msg::USAGE),
                )
                .await;
            return Ok(());
        };
        let identifier = match FlightIdentifier::parse(input) {
            Ok(id) => id,
            Err(e) => {
                ctx.sender
                    .reply(
                        &ctx.privmsg,
                        error_reply(&ctx.settings, ReplyEmoteCategory::Invalid, e),
                    )
                    .await;
                return Ok(());
            }
        };
        let today = crate::util::to_berlin(self.clock.now_utc()).date();
        let (date, ping) = match parse_options(options, today) {
            Ok(options) => options,
            Err(e) => {
                ctx.sender
                    .reply(
                        &ctx.privmsg,
                        error_reply(&ctx.settings, ReplyEmoteCategory::Invalid, e),
                    )
                    .await;
                return Ok(());
            }
        };
        let user = &ctx.privmsg.sender.login;
        if let Err(remaining) = ctx.try_acquire_cooldown(&self.cooldown, user).await {
            debug!(user = %user, remaining_secs = remaining.as_secs(), "!track on cooldown");
            ctx.sender
                .reply(&ctx.privmsg, cooldown_reply(&ctx.settings, remaining))
                .await;
            return Ok(());
        }
        let cmd = TrackerCommand::Track {
            identifier,
            date,
            ping,
            requested_by: ctx.privmsg.sender.login.clone(),
            requested_by_id: ctx.privmsg.sender.id.clone(),
            reply_to: ctx.sender.reply_to(&ctx.privmsg),
        };

        if let Err(e) = self.tracker_tx.send(cmd).await {
            crate::log_handled!(error, e, "Failed to send track command to flight tracker");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_accept_dates_and_ping_in_any_order() {
        let today = Date::constant(2026, 12, 25);
        let on = |y, m, d| Some(Date::constant(y, m, d));
        for (args, expected) in [
            ("", Some((None, false))),
            ("ping", Some((None, true))),
            ("2026-12-27 ping", Some((on(2026, 12, 27), true))),
            ("PING 27.12.2026", Some((on(2026, 12, 27), true))),
            ("27.12.", Some((on(2026, 12, 27), false))),
            // No year: the next such day, across the turn of the year.
            ("3.1", Some((on(2027, 1, 3), false))),
            // An overnight flight from yesterday may still be in the air.
            ("24.12.", Some((on(2026, 12, 24), false))),
            ("2026-12-23", None),
            ("2027-01-24", Some((on(2027, 1, 24), false))),
            ("2027-01-25", None),
            ("31.2.", None),
            ("samstag", None),
            ("27.12. 28.12.", None),
        ] {
            let args_vec: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
            assert_eq!(parse_options(&args_vec, today).ok(), expected, "{args:?}");
        }
    }
}
