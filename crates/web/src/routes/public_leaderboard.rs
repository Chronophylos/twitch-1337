//! Public, unauthenticated `GET /1337`: the full 1337 ranking of the current
//! season, then every finished season, each with its slowest time from the hall
//! of shame, as a standalone German page, linked from `!1337` when the dashboard
//! is enabled. Reads the same in-memory leaderboard and the same [`ranking`] as
//! `!1337` and the dashboard `/leaderboard`, so the three cannot disagree.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::response::Response;
use axum::routing::get;
use jiff::civil::Date;
use tokio::sync::RwLock;
use twitch_1337_core::commands::leaderboard::{PersonalBest, ranking};
use twitch_1337_core::twitch::handlers::tracker_1337::format_remaining;
use twitch_1337_core::{LeaderboardSeason, PersonalWorst, current_season_number};

use crate::error::WebError;
use crate::routes::render;

type Leaderboard = Arc<RwLock<HashMap<String, PersonalBest>>>;
type HallOfShame = Arc<RwLock<HashMap<String, PersonalWorst>>>;
type Seasons = Arc<RwLock<Vec<LeaderboardSeason>>>;

#[derive(askama::Template)]
#[template(path = "leaderboard/public.html")]
struct PublicPage<'a> {
    channel: &'a str,
    /// Number of the current season.
    season: u32,
    rows: Vec<RowView>,
    slowest: Option<SlowestView>,
    /// Newest first.
    finished: Vec<SeasonView>,
}

struct SeasonView {
    number: u32,
    ended: String,
    rows: Vec<RowView>,
    slowest: Option<SlowestView>,
}

struct SlowestView {
    login: String,
    remaining: String,
    date: String,
}

struct RowView {
    rank: usize,
    login: String,
    ms: u64,
    date: String,
}

pub fn router(
    leaderboard: Leaderboard,
    hall_of_shame: HallOfShame,
    seasons: Seasons,
    channel: Arc<str>,
) -> Router {
    Router::new().route(
        "/1337",
        get(move || async move { page(&leaderboard, &hall_of_shame, &seasons, &channel).await }),
    )
}

async fn page(
    leaderboard: &Leaderboard,
    hall_of_shame: &HallOfShame,
    seasons: &Seasons,
    channel: &str,
) -> Result<Response, WebError> {
    let page = {
        // All held at once, in the tracker's lock order, so a season ending
        // right now shows up exactly once.
        let lb = leaderboard.read().await;
        let shame = hall_of_shame.read().await;
        let seasons = seasons.read().await;
        PublicPage {
            channel,
            season: current_season_number(&seasons),
            rows: rows(&lb),
            slowest: slowest(&shame),
            finished: seasons
                .iter()
                .rev()
                .map(|season| SeasonView {
                    number: season.number,
                    ended: german_date(season.ended),
                    rows: rows(&season.leaderboard),
                    slowest: slowest(&season.hall_of_shame),
                })
                .collect(),
        }
    };
    render(&page)
}

fn rows(leaderboard: &HashMap<String, PersonalBest>) -> Vec<RowView> {
    ranking(leaderboard)
        .into_iter()
        .enumerate()
        .map(|(i, (login, pb))| RowView {
            rank: i + 1,
            login: login.to_owned(),
            ms: pb.ms,
            date: german_date(pb.date),
        })
        .collect()
}

/// The slowest time; on a tie the first login, so reloads agree.
fn slowest(hall_of_shame: &HashMap<String, PersonalWorst>) -> Option<SlowestView> {
    let worst = hall_of_shame
        .values()
        .max_by(|a, b| a.ms.cmp(&b.ms).then_with(|| b.login.cmp(&a.login)))?;
    Some(SlowestView {
        login: worst.login.clone(),
        remaining: format_remaining(worst.ms),
        date: german_date(worst.date),
    })
}

/// `dd.mm.yyyy`, like `!1337`.
fn german_date(date: Date) -> String {
    date.strftime("%d.%m.%Y").to_string()
}
