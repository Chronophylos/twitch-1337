//! Public, unauthenticated `GET /1337`: the full 1337 ranking of the current
//! season, then every finished season, as a standalone German page, linked
//! from `!1337` when the dashboard is enabled. Reads the same in-memory
//! leaderboard and the same [`ranking`] as `!1337` and the dashboard
//! `/leaderboard`, so the three cannot disagree.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::response::Response;
use axum::routing::get;
use jiff::civil::Date;
use tokio::sync::RwLock;
use twitch_1337_core::commands::leaderboard::{PersonalBest, ranking};
use twitch_1337_core::{LeaderboardSeason, current_season_number};

use crate::error::WebError;
use crate::routes::render;

type Leaderboard = Arc<RwLock<HashMap<String, PersonalBest>>>;
type Seasons = Arc<RwLock<Vec<LeaderboardSeason>>>;

#[derive(askama::Template)]
#[template(path = "leaderboard/public.html")]
struct PublicPage<'a> {
    channel: &'a str,
    /// Number of the current season.
    season: u32,
    rows: Vec<RowView>,
    /// Newest first.
    finished: Vec<SeasonView>,
}

struct SeasonView {
    number: u32,
    ended: String,
    rows: Vec<RowView>,
}

struct RowView {
    rank: usize,
    login: String,
    ms: u64,
    date: String,
}

pub fn router(leaderboard: Leaderboard, seasons: Seasons, channel: Arc<str>) -> Router {
    Router::new().route(
        "/1337",
        get(move || async move { page(&leaderboard, &seasons, &channel).await }),
    )
}

async fn page(
    leaderboard: &Leaderboard,
    seasons: &Seasons,
    channel: &str,
) -> Result<Response, WebError> {
    let page = {
        // Both held at once, in the tracker's lock order, so a season ending
        // right now shows up exactly once.
        let lb = leaderboard.read().await;
        let seasons = seasons.read().await;
        PublicPage {
            channel,
            season: current_season_number(&seasons),
            rows: rows(&lb),
            finished: seasons
                .iter()
                .rev()
                .map(|season| SeasonView {
                    number: season.number,
                    ended: german_date(season.ended),
                    rows: rows(&season.leaderboard),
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

/// `dd.mm.yyyy`, like `!1337`.
fn german_date(date: Date) -> String {
    date.strftime("%d.%m.%Y").to_string()
}
