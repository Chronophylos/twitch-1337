//! `!up <PLZ/ICAO/IATA/Ort>` — list aircraft visible above the resolved location.

use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr as _};
use tracing::{debug, error, warn};
use twitch_irc::{login::LoginCredentials, message::PrivmsgMessage, transport::Transport};

use crate::commands::{
    CommandCancellation, CommandTaskGroup,
    reply_emotes::{ReplyEmoteCategory, cooldown_reply, error_reply},
};
use crate::settings::SettingsHandle;
use crate::twitch::ChatSender;

use super::super::client::AviationClient;
use super::super::formatting::format_altitude;
use super::super::location::{ResolveResult, ResolvedLocation, resolve_location};
use super::super::types::{AltBaro, NearbyAircraft};

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const USAGE: &str = "Benutzung: !up <PLZ/ICAO/IATA/Ort>";
    pub const UNKNOWN_PLZ: &str = "Kenne ich nicht die PLZ";
    pub const UNKNOWN_LOCATION: &str = "Kenne ich nicht";
    pub const FAILED: &str = "Da ist was schiefgelaufen";

    pub fn nothing_above(place: impl Display) -> String {
        format!("Nix los über {place}")
    }
    pub fn aircraft_above(total: usize, place: impl Display, list: impl Display) -> String {
        format!("✈ {total} Flieger über {place}: {list}")
    }
}

const UP_SEARCH_RADIUS_NM: u16 = 15;
const UP_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const UP_ADSB_TIMEOUT: Duration = Duration::from_secs(10);
const UP_ADSBDB_TIMEOUT: Duration = Duration::from_secs(5);
const UP_MAX_CANDIDATES: usize = 10;
const UP_MAX_RESULTS: usize = 5;
const UP_CONE_REFERENCE_ALT_FT: f64 = 35_000.0;

fn cone_distance_nm(ac: &NearbyAircraft, center_lat: f64, center_lon: f64) -> Option<f64> {
    let (Some(ac_lat), Some(ac_lon), Some(alt)) = (ac.lat, ac.lon, &ac.alt_baro) else {
        return None;
    };
    let alt_ft = match alt {
        AltBaro::Feet(ft) if *ft > 0 => *ft as f64,
        _ => return None,
    };
    let distance =
        random_flight::geo::haversine_distance_nm(center_lat, center_lon, ac_lat, ac_lon);
    let max_distance = alt_ft * f64::from(UP_SEARCH_RADIUS_NM) / UP_CONE_REFERENCE_ALT_FT;
    if distance <= max_distance {
        Some(distance)
    } else {
        None
    }
}

pub async fn up_command<T, L>(
    privmsg: &PrivmsgMessage,
    sender: &Arc<ChatSender<T, L>>,
    settings: &SettingsHandle,
    aviation_client: &AviationClient,
    input: &str,
    cooldown: &crate::cooldown::PerUserCooldown,
    cancellation: CommandCancellation,
) -> Result<()>
where
    T: Transport,
    L: LoginCredentials,
{
    cancellation.check()?;
    let user = &privmsg.sender.login;
    let input = input.trim();

    // Empty input
    if input.is_empty() {
        cancellation.check()?;
        sender
            .reply(
                privmsg,
                error_reply(settings, ReplyEmoteCategory::Invalid, msg::USAGE),
            )
            .await;
        return Ok(());
    }

    if let Err(remaining) = cooldown.try_acquire(user).await {
        cancellation.check()?;
        debug!(user = %user, remaining_secs = remaining.as_secs(), "!up on cooldown");
        sender
            .reply(privmsg, cooldown_reply(settings, remaining))
            .await;
        return Ok(());
    }
    cancellation.check()?;

    // Resolve location
    let location = match cancellation
        .race(resolve_location(input, aviation_client))
        .await?
    {
        Ok(ResolveResult::Found(loc)) => loc,
        Ok(ResolveResult::PlzNotFound) => {
            cancellation.check()?;
            sender
                .reply(
                    privmsg,
                    error_reply(settings, ReplyEmoteCategory::Invalid, msg::UNKNOWN_PLZ),
                )
                .await;
            return Ok(());
        }
        Ok(ResolveResult::NotFound) => {
            cancellation.check()?;
            sender
                .reply(
                    privmsg,
                    error_reply(settings, ReplyEmoteCategory::Invalid, msg::UNKNOWN_LOCATION),
                )
                .await;
            return Ok(());
        }
        Err(e) => {
            cancellation.check()?;
            crate::log_handled!(error, e, input = %input, "Location resolution failed");
            sender
                .reply(
                    privmsg,
                    error_reply(settings, ReplyEmoteCategory::Failure, msg::FAILED),
                )
                .await;
            return Ok(());
        }
    };

    cancellation.check()?;
    let ResolvedLocation {
        lat,
        lon,
        display_name,
    } = &location;
    debug!(input = %input, lat = %lat, lon = %lon, display = %display_name, "Looking up aircraft");

    // Wrap entire API flow in overall timeout
    let lookup = tokio::time::timeout(UP_COMMAND_TIMEOUT, async {
        cancellation.check()?;
        // Fetch nearby aircraft
        #[expect(
            clippy::map_err_ignore,
            reason = "tokio Elapsed carries nothing beyond the timeout itself"
        )]
        let aircraft = tokio::time::timeout(
            UP_ADSB_TIMEOUT,
            aviation_client.get_aircraft_nearby(*lat, *lon, UP_SEARCH_RADIUS_NM),
        )
        .await
        .map_err(|_| eyre::eyre!("ADS-B request timed out"))?
        .wrap_err("ADS-B request failed")?;
        cancellation.check()?;

        // Filter by cone visibility, then by identifier (callsign → registration → hex)
        let candidates: Vec<_> = aircraft
            .iter()
            .filter_map(|ac| {
                let distance_nm = cone_distance_nm(ac, *lat, *lon)?;
                let callsign = ac
                    .flight
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let registration =
                    ac.r.as_ref()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                let hex = ac
                    .hex
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let id = callsign
                    .clone()
                    .or_else(|| registration.clone())
                    .or_else(|| hex.clone())?;
                Some((id, callsign, ac, distance_nm))
            })
            .take(UP_MAX_CANDIDATES)
            .collect();

        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        // Fetch routes concurrently through the command task group. A child
        // panic/cleanup failure is surfaced to the command and also escalates
        // through the manager's group event.
        let group = CommandTaskGroup::current()
            .ok_or_else(|| eyre::eyre!("!up has no active command task group"))?;
        let mut receivers = Vec::with_capacity(candidates.len());
        for (id, callsign, ac, distance_nm) in &candidates {
            let av_client = aviation_client.clone();
            let id_owned = id.clone();
            let callsign_owned = callsign.clone();
            let icao_type = ac.t.clone();
            let alt = ac.alt_baro.clone();
            let dist = *distance_nm;
            #[expect(
                clippy::expect_used,
                reason = "candidates passed cone_distance_nm, which returns None without lat/lon"
            )]
            let (ac_lat, ac_lon) = (
                ac.lat.expect("lat guaranteed by cone_distance_nm"),
                ac.lon.expect("lon guaranteed by cone_distance_nm"),
            );
            let bearing = random_flight::geo::initial_bearing(*lat, *lon, ac_lat, ac_lon);
            let route_cancellation = cancellation.clone();
            let direction = match random_flight::geo::cardinal_direction(bearing) {
                "N" => "⬆️",
                "NE" => "↗️",
                "E" => "➡️",
                "SE" => "↘️",
                "S" => "⬇️",
                "SW" => "↙️",
                "W" => "⬅️",
                "NW" => "↖️",
                _ => "?",
            };
            let receiver = group.spawn_child(async move {
                if route_cancellation.is_cancelled() {
                    return (id_owned, icao_type, alt, None, dist, direction);
                }
                let route = match callsign_owned {
                    Some(cs) => {
                        let lookup = tokio::time::timeout(
                            UP_ADSBDB_TIMEOUT,
                            av_client.get_flight_route(&cs),
                        );
                        let Ok(res) = route_cancellation.race(lookup).await else {
                            return (id_owned, icao_type, alt, None, dist, direction);
                        };
                        match res {
                            Ok(Ok(r)) => r,
                            Ok(Err(e)) => {
                                crate::log_handled!(warn, e, callsign = %cs, "adsbdb lookup failed");
                                None
                            }
                            Err(_) => {
                                warn!(callsign = %cs, "adsbdb lookup timed out");
                                None
                            }
                        }
                    }
                    None => None,
                };
                (id_owned, icao_type, alt, route, dist, direction)
            })?;
            receivers.push(receiver);
        }

        let mut results = Vec::with_capacity(receivers.len());
        for receiver in receivers {
            #[expect(
                clippy::map_err_ignore,
                reason = "oneshot RecvError only means the child was dropped before replying"
            )]
            results.push(
                receiver
                    .await
                    .map_err(|_| eyre::eyre!("!up route child task ended unexpectedly"))?,
            );
        }

        results.sort_by(|a, b| a.4.partial_cmp(&b.4).unwrap_or(std::cmp::Ordering::Equal));

        Ok::<_, eyre::Report>(results)
    });
    let result = cancellation.race(lookup).await?;
    let response = match result {
        Ok(Ok(entries)) if entries.is_empty() => msg::nothing_above(display_name),
        Ok(Ok(entries)) => {
            let total = entries.len();
            let parts: Vec<String> = entries
                .iter()
                .take(UP_MAX_RESULTS)
                .map(|(id, icao_type, alt, route, dist, direction)| {
                    let typ = icao_type.as_deref().unwrap_or("?");
                    let alt_str = format_altitude(alt);
                    match route {
                        Some(r) => format!(
                            "{id} ({typ}) {origin}→{dest} {alt_str} {dist:.1}nm {direction}",
                            origin = r.origin.code(),
                            dest = r.destination.code(),
                        ),
                        None => format!("{id} ({typ}) {alt_str} {dist:.1}nm {direction}"),
                    }
                })
                .collect();
            let joined = parts.join(" | ");
            msg::aircraft_above(total, display_name, joined)
        }
        Ok(Err(e)) => {
            crate::log_handled!(error, e, input = %input, "!up command failed");
            error_reply(settings, ReplyEmoteCategory::Failure, msg::FAILED)
        }
        Err(_) => {
            error!(input = %input, "!up command timed out");
            error_reply(settings, ReplyEmoteCategory::Timeout, msg::FAILED)
        }
    };

    cancellation.check()?;
    sender.reply(privmsg, response).await;

    Ok(())
}
