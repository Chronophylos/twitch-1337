//! Made-up data for the dashboard pages the running bot normally fills: the
//! `/commands` catalog with Aurora tools and the Rat section, the
//! leaderboard, the feedback inbox, proactive decisions, tracked flights, Volanta pilots and the emote tracker.
//! The browser e2e tests (`testing`) and the `web-dev` bin (`dev-login`)
//! seed from here, so both render the same rows. Never in production.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use jiff::civil::date;
use jiff::{SignedDuration, Timestamp};
use tokio::sync::mpsc;
use twitch_1337_core::ai::proactive::{
    Author, Block, Choice, Evaluation, Line, Outcome, Remaining, RunState, Selected, Status,
};
use twitch_1337_core::ai::toolbox::ViewerToolInfo;
use twitch_1337_core::aviation::tracker::{ArrivalProgress, TrackedFlightView, TrackerCommand};
use twitch_1337_core::aviation::volanta::VolantaHub;
use twitch_1337_core::aviation::volanta::client::{LiveFlight, LivePosition};
use twitch_1337_core::aviation::volanta::state::{Progress, Track, VolantaState};
use twitch_1337_core::commands::leaderboard::PersonalBest;
use twitch_1337_core::commands::{CommandCatalog, CommandInfo, CommandKind, Permission};
use twitch_1337_core::emote_tracker::{
    EmoteTrackerHandle, NewSetEvent, NewUsageEvent, SetEventKind,
};
use twitch_1337_core::feedback::{EntryState, FeedbackEntry};
use twitch_1337_core::util::to_berlin;
use twitch_1337_core::{LeaderboardSeason, PersonalWorst};

use crate::state::WebState;

/// Fills everything `/commands` renders: the [`FixtureCommandCatalog`],
/// [`AURORA_TOOLS`], and the Rat section (`council.rat.enabled`, in memory
/// only, so a data dir keeps its stored value until a `/settings` save).
pub fn fill_commands_page(state: &WebState) {
    state
        .command_catalog
        .set(Arc::new(FixtureCommandCatalog))
        .ok();
    state.aurora_tools.initialize(|| AURORA_TOOLS.to_vec());
    let mut settings = (*state.settings.load()).clone();
    settings.council.rat.enabled = true;
    state.settings.store(Arc::new(settings));
}

/// Made-up Aurora tools for `/commands`: the real ones live in the bot's
/// toolbox. One short row, one that wraps.
const AURORA_TOOLS: [ViewerToolInfo; 2] = [
    ViewerToolInfo {
        display_name: "Würfel",
        description: "Würfelt eine Zahl.",
        example: "!ai Würfel für mich.",
    },
    ViewerToolInfo {
        display_name: "Fahrplanauskunft",
        description: "Sucht Verbindungen zwischen zwei Bahnhöfen und zeigt Abfahrt, Umstiege und die aktuelle Verspätung.",
        example: "!ai Wie komme ich morgen um 09:00 von Frankfurt nach Berlin, ohne umzusteigen?",
    },
];

/// Made-up commands for `/commands`, not the real registry (that needs the
/// bot's `Services`). Covers what the page must lay out: several aliases,
/// the Mod badge, a long usage, a long description, pings.
pub struct FixtureCommandCatalog;

impl CommandCatalog for FixtureCommandCatalog {
    fn catalog(&self) -> Vec<CommandInfo> {
        let info = |name: &str,
                    aliases: &[&str],
                    kind: CommandKind,
                    permission: Permission,
                    usage: &str,
                    description: &str| CommandInfo {
            name: name.to_owned(),
            aliases: aliases.iter().map(|&a| a.to_owned()).collect(),
            kind,
            permission,
            description: description.to_owned(),
            usage: usage.to_owned(),
        };
        use CommandKind::{Command, Ping};
        use Permission::{Everyone, Moderator};
        vec![
            info(
                "!remind",
                &["!remindme"],
                Command,
                Everyone,
                twitch_1337_core::reminders::msg::USAGE,
                twitch_1337_core::reminders::msg::DESCRIPTION,
            ),
            info(
                "!ai",
                &["@aurora"],
                Command,
                Everyone,
                "!ai <anweisung>",
                "Aurora antwortet im Chat",
            ),
            info(
                "!help",
                &["!hilfe", "!befehle", "!commands", "!h"],
                Command,
                Everyone,
                "!help [befehl]",
                "Zeigt die Beschreibung und Nutzung eines Befehls oder verlinkt diese Seite",
            ),
            info(
                "!track",
                &["!flug"],
                Command,
                Everyone,
                "!track <callsign/hex/flugnummer> [abflug-icao] [ziel-icao] [flugzeugtyp] [reiseflughöhe]",
                "Verfolgt einen Flug",
            ),
            info(
                "!feedback",
                &[],
                Command,
                Everyone,
                "!feedback <text>",
                "Schickt Feedback an die Mods. Lange Nachrichten werden gekürzt, Links bleiben erhalten, und die Mods sehen den Absender im Dashboard unter Feedback.",
            ),
            info(
                "!suspend",
                &[],
                Command,
                Moderator,
                "!suspend <command> [dauer]",
                "Command zeitweise stummschalten",
            ),
            info(
                "!unsuspend",
                &[],
                Command,
                Moderator,
                "!unsuspend <command>",
                "Stummschaltung eines Commands aufheben",
            ),
            info(
                "!kaffee",
                &[],
                Ping,
                Everyone,
                "!kaffee",
                "Pingt alle Mitglieder von kaffee",
            ),
            info(
                "!raid",
                &["!raiders"],
                Ping,
                Everyone,
                "!raid",
                "Pingt alle Mitglieder von raid",
            ),
        ]
    }
}

/// Personal bests for `/leaderboard` and `/1337`: more rows than `!1337`
/// shows, with a tie (`carl`/`dora`) only the login orders. `/1337` also gets
/// slowest times and one finished season.
pub async fn seed_leaderboard(state: &WebState) {
    let mut lb = state.leaderboard.write().await;
    for (login, ms, day) in [
        ("anna", 100, 3),
        ("bert", 200, 5),
        ("carl", 300, 7),
        ("dora", 300, 9),
        ("emil", 500, 11),
        ("fritz", 650, 13),
        ("gerd", 720, 15),
        ("hans", 810, 17),
        ("ida", 905, 19),
        ("jan", 999, 21),
        ("kurt", 999, 23),
        ("lena_mit_einem_sehr_langen_namen", 999, 25),
    ] {
        lb.insert(
            format!("id-{login}"),
            PersonalBest {
                ms,
                date: date(2026, 3, day),
                login: login.to_owned(),
            },
        );
    }
    drop(lb);
    let worst = |login: &str, ms, date| PersonalWorst {
        ms,
        date,
        login: login.to_owned(),
    };
    state.hall_of_shame.write().await.insert(
        "id-lena".to_owned(),
        worst(
            "lena_mit_einem_sehr_langen_namen",
            58_791,
            date(2026, 3, 12),
        ),
    );
    let shame = worst("bert", 59_950, date(2026, 2, 6));
    let bests = [("anna", 0, 14), ("bert", 120, 2)].map(|(login, ms, day)| {
        let date = date(2026, 2, day);
        let login = login.to_owned();
        (format!("id-{login}"), PersonalBest { ms, date, login })
    });
    state
        .leaderboard_seasons
        .write()
        .await
        .push(LeaderboardSeason {
            number: 1,
            ended: date(2026, 2, 14),
            leaderboard: bests.into(),
            hall_of_shame: [("id-bert".to_owned(), shame)].into(),
        });
}

/// New entries in the feedback inbox: short, long, and markup-looking text.
pub async fn seed_feedback(state: &WebState) {
    for (id, text) in [
        (1, "der ping command ist kaputt"),
        (
            2,
            "Wäre cool, wenn !fl auch Alternates vorschlagen könnte. Manchmal ist der Zielflughafen zu, und dann muss man im Chat nachfragen, welcher in der Nähe offen hat.",
        ),
        (3, "<b>bold</b> & {mentions} sollte escaped werden"),
    ] {
        state
            .feedback
            .insert_for_tests(FeedbackEntry {
                id,
                user_id: format!("u{id}"),
                login: format!("viewer{id}"),
                text: text.to_owned(),
                created_at: Timestamp::now(),
                classification: None,
                state: EntryState::New,
            })
            .await;
    }
}

/// One proactive decision per outcome Mods can meet on `/aurora`.
pub fn seed_proactive(state: &WebState) {
    let now = Timestamp::now();
    let line = |login: &str, text: &str| {
        Selected::Line(Arc::new(Line {
            at: now,
            message_id: None,
            author: Author::Chatter { user_id: None },
            login: login.to_owned(),
            display_name: login.to_owned(),
            text: text.to_owned(),
        }))
    };
    let speak = |probability| Some((Choice::Speak, probability));
    let rows = [
        (
            speak(0.93),
            line("mia", "mein Kaffee ist schon wieder kalt"),
            Outcome::Sent,
        ),
        (speak(0.9), line("tom", "Montag halt"), Outcome::TurnSilent),
        (None, Selected::Nothing, Outcome::Failed),
        (
            Some((Choice::Ignore, 0.97)),
            Selected::Nothing,
            Outcome::Silent,
        ),
        (speak(0.88), Selected::Removed, Outcome::WouldSpeak),
        (
            speak(0.91),
            line(
                "lena_mit_einem_sehr_langen_namen",
                "Weiß jemand, warum der Zug nach Hamburg heute schon wieder eine Stunde Verspätung hat? Ich stehe hier seit Ewigkeiten <b>rum</b>.",
            ),
            Outcome::Suppressed(Block::Cooldown),
        ),
        (
            speak(0.94),
            line("anna", "was kocht man aus Reis und Kichererbsen"),
            Outcome::WouldSpeak,
        ),
    ];
    let count = rows.len() as i64;
    for (i, (answer, selected, outcome)) in (0..).zip(rows) {
        state.proactive.record(Evaluation {
            at: now - SignedDuration::from_mins((count - i) * 3),
            candidates: 4,
            answer,
            selected,
            outcome,
            writes: usize::from(outcome == Outcome::Sent),
        });
        state.proactive.count_request();
        state.proactive.count_cost(0.0002);
    }
    for block in [Block::FastChat, Block::FastChat, Block::DecisionBudget] {
        state.proactive.count_skip(block);
    }
    let remaining = |messages, cooldown| Remaining {
        decisions: 55,
        turns: 14,
        messages: Some(messages),
        cooldown,
    };
    state.proactive.publish(Status {
        state: RunState::Observing,
        paused: false,
        limited_until: None,
        waiting: 2,
        writing: false,
        real: remaining(10, SignedDuration::ZERO),
        simulated: remaining(9, SignedDuration::from_secs(130)),
    });
}

/// What a `TrackerCommand::Snapshot` reply looks like for `/flights`: one in
/// the air, one with a schedule, one waiting for its day, one without anything.
pub fn tracked_flights() -> Vec<TrackedFlightView> {
    let now = Timestamp::now();
    vec![
        TrackedFlightView {
            identifier: "DLH123".into(),
            callsign: Some("DLH123".into()),
            owner_login: "alice".into(),
            phase: "Descent".into(),
            altitude_ft: Some(14000),
            ground_speed_kts: Some(380.0),
            last_seen_secs_ago: Some(12),
            scheduled_departure: Some(now - SignedDuration::from_hours(26)),
            expected_arrival: Some(now + SignedDuration::from_mins(25)),
            arrival_ping: true,
            arrival: ArrivalProgress::Announced,
            ..Default::default()
        },
        TrackedFlightView {
            identifier: "RYR42AB".into(),
            callsign: Some("RYR42AB".into()),
            owner_login: "lena_mit_einem_sehr_langen_namen".into(),
            phase: "Unknown".into(),
            scheduled_departure: Some(now + SignedDuration::from_hours(3)),
            arrival_ping: true,
            ..Default::default()
        },
        TrackedFlightView {
            identifier: "AUA77".into(),
            callsign: Some("AUA77".into()),
            owner_login: "alice".into(),
            phase: "Unknown".into(),
            flight_date: Some(to_berlin(now + SignedDuration::from_hours(48)).date()),
            ..Default::default()
        },
        TrackedFlightView {
            identifier: "N172SP".into(),
            callsign: None,
            owner_login: "bob".into(),
            phase: "Ground".into(),
            altitude_ft: None,
            ground_speed_kts: Some(8.0),
            last_seen_secs_ago: Some(240),
            ..Default::default()
        },
    ]
}

/// Gives the pilots on the stored watchlist sample states, in turn: flying and
/// tracked by someone else, flying untracked, on the ground, out of the feed,
/// armed, not flying, and a name without a user id. The settings stay as they
/// are: a `/settings` save would write made-up pilots into the data dir. `dir`
/// gets the changes made on the page.
pub fn seed_volanta(state: &mut WebState, dir: &Path) {
    let now = Timestamp::now();
    let flight = |id: &str, on_ground: bool| LiveFlight {
        id: id.to_owned(),
        flight_number: Some("DLH400".into()),
        origin_icao: Some("EDDF".into()),
        destination_icao: Some("KJFK".into()),
        aircraft_icao: Some("A339".into()),
        aircraft_registration: Some("D-ANRA".into()),
        position: Some(LivePosition {
            altitude: Some(if on_ground { 364.0 } else { 36012.4 }),
            ground_speed: Some(if on_ground { 14.0 } else { 471.0 }),
            on_ground,
            time: Some(now),
        }),
        ..LiveFlight::default()
    };
    let mut volanta = VolantaState::default();
    let mut live = HashMap::new();
    for (i, pilot) in state.settings.load().volanta.pilots.iter().enumerate() {
        let id = pilot.to_ascii_lowercase();
        let track = |flight: Option<Progress>| Track {
            pilot: pilot.clone(),
            requested_by: "alice".into(),
            requested_by_id: Some("4242".into()),
            tracked_at: now,
            flight,
        };
        match i % 7 {
            0 => {
                let flight = flight(&id, false);
                let progress = Progress::from_sample(&flight, now);
                volanta.tracks.insert(id.clone(), track(Some(progress)));
                live.insert(id.clone(), flight);
            }
            1 => {
                live.insert(id.clone(), flight(&id, false));
            }
            2 => {
                let no_plan = LiveFlight {
                    flight_number: None,
                    callsign: Some("DEABC".into()),
                    origin_icao: None,
                    destination_icao: None,
                    ..flight(&id, true)
                };
                live.insert(id.clone(), no_plan);
            }
            3 => {
                let progress = Progress {
                    missing_since: Some(now - SignedDuration::from_mins(12)),
                    ..Progress::from_sample(&flight(&id, false), now)
                };
                volanta.tracks.insert(id.clone(), track(Some(progress)));
            }
            4 => {
                volanta.tracks.insert(id.clone(), track(None));
            }
            5 => {}
            _ => continue,
        }
        volanta.ids.insert(id.clone(), id);
    }
    state.volanta = Arc::new(VolantaHub::for_tests(dir, volanta, Some(live), now));
}

/// Answers every `TrackerCommand::Snapshot` with [`tracked_flights`] until
/// the sender (`WebState::tracker_tx`) is dropped.
pub async fn answer_flight_snapshots(mut rx: mpsc::Receiver<TrackerCommand>) {
    while let Some(cmd) = rx.recv().await {
        if let TrackerCommand::Snapshot { reply } = cmd {
            reply.send(tracked_flights()).ok();
        }
    }
}

/// Four emotes on the set with bootstrap events, usage (one flagged), and a
/// meaning, so `/emotes`, `/emotes/audit`, `/emotes/usage` and
/// `/emotes/meanings` all have rows.
pub async fn seed_emote_tracker(tracker: &EmoteTrackerHandle) -> eyre::Result<()> {
    // Real 7TV global emotes, so their images load.
    const DANK: &str = "01GCVYQFF00002V2TK95VWTGZJ";
    const PETPET: &str = "01HFZ67YMR000DHPKFNKZQA9FD";
    const WIDE: &str = "01M7E6AF64KKE728WCMJQ8M9R1";
    // Made up: its image fails to load.
    const RAT: &str = "bbbbbbbbbbbbbbbbbbbbbbbb";
    for (at, id, name) in [
        (100, DANK, "FeelsDankMan"),
        (101, RAT, "RatShake"),
        (102, PETPET, "PETPET"),
        (103, WIDE, "7Cinema"),
    ] {
        tracker.upsert_emote(id, name, true, at).await?;
        tracker
            .insert_set_event(NewSetEvent {
                at,
                kind: SetEventKind::Bootstrap,
                emote_id: Some(id.into()),
                old_name: None,
                new_name: Some(name.into()),
                actor_7tv_id: None,
                actor_username: None,
                actor_display_name: None,
                gap_from: None,
                gap_to: None,
                requester_login: None,
                requester_twitch_id: None,
                via: None,
                attribution_method: None,
            })
            .await?;
    }
    tracker
        .insert_usage_events(
            [
                (200, DANK, "1", "alice", false),
                (201, RAT, "1", "alice", false),
                (202, RAT, "3", "bob", false),
                (203, DANK, "2", "supibot", true),
                (204, PETPET, "3", "bob", false),
                (205, WIDE, "1", "alice", false),
            ]
            .map(|(at, emote_id, user_id, login, flagged)| NewUsageEvent {
                message_id: None,
                at,
                emote_id: emote_id.into(),
                twitch_user_id: user_id.into(),
                login: Some(login.into()),
                flagged,
            })
            .into(),
        )
        .await?;
    tracker
        .upsert_emote_meaning(
            RAT,
            "zitternde Ratte",
            Some("Aufregung, Nervosität"),
            Some("wenn etwas Spannendes passiert"),
            None,
            300,
        )
        .await?;
    Ok(())
}
