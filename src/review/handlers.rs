use std::{sync::OnceLock, time::Duration};

use axum::{
    extract::{Path, Query, State},
    Extension, Json,
};
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tracing::{error, instrument, warn};

use super::replay::{player_turns, seats_from, ReplayError, ReviewPosition};
use crate::{
    bot::ai_strategy::build_bot_service_url_from_env,
    session::SessionClaims,
    shared::{AppError, AppState},
    stats::{CompletedGameDetailResponse, StatsGameFilter},
};

const REPLAY_PATH: &str = "/api/v1/review/replay";
const COMPARE_PATH: &str = "/api/v1/review/compare";
const TENDENCIES_PATH: &str = "/api/v1/review/tendencies";
/// How many of the player's latest games their tendencies come from.
const TENDENCY_GAMES: u32 = 100;
/// Comparing moves plays out hundreds of games, and may first wait for another review.
const REVIEW_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize)]
struct ReplayRequest {
    positions: Vec<ReviewPosition>,
}

#[derive(Debug, Deserialize)]
struct ReplayResponse {
    turns: Vec<ReviewedTurn>,
}

#[derive(Debug, Serialize)]
struct CompareRequest<'a> {
    review_id: &'a str,
    position: ReviewPosition,
}

/// What the Expert would have done on one of the player's turns.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReviewedTurn {
    sequence: u32,
    same_as_expert: bool,
    /// The Expert's move or, when the player made that same move, the next best one.
    other: Vec<String>,
    /// The rest of the game from `other`, with the real cards and the Expert in every seat.
    line: Vec<Vec<String>>,
}

/// Win chances for one turn.
#[derive(Debug, Serialize, Deserialize)]
pub struct TurnReviewResponse {
    verdict: String, // same, close or mistake
    made_win_chance: f64,
    other_win_chance: f64,
    reason: String,
}

#[derive(Debug, Deserialize)]
pub struct TendenciesQuery {
    #[serde(default)]
    filter: StatsGameFilter,
}

#[derive(Debug, Serialize)]
struct GameToScan {
    review_id: String,
    positions: Vec<ReviewPosition>,
}

#[derive(Debug, Serialize)]
struct TendenciesRequest {
    games: Vec<GameToScan>,
}

/// The player's clear mistakes in their latest games. Worked out on every request, never stored.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TendenciesResponse {
    /// Newest first. Games that cannot be reviewed are left out.
    games: Vec<TendencyGame>,
    /// How many games there are to cover. The bot service stops after a while and remembers what it
    /// has done, so when this is more than `games`, asking again covers more.
    #[serde(skip_deserializing)]
    games_to_check: usize,
    situations: Vec<SituationSummary>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TendencyGame {
    #[serde(rename(deserialize = "review_id"))]
    game_id: String,
    turns: u32, // only turns with more than one legal move
    mistakes: Vec<TendencyMistake>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TendencyMistake {
    sequence: u32,
    tag: String,
    cost: f64, // in cards, with a win worth 12
}

#[derive(Debug, Serialize, Deserialize)]
struct SituationSummary {
    situation: String, // lead, single, pair, triple or five_card
    turns: u32,
    mistakes: u32,
}

#[derive(Debug, Serialize)]
pub struct ReviewPlayer {
    player_uuid: String,
    display_name: Option<String>,
    is_bot: bool,
}

#[derive(Debug, Serialize)]
pub struct ReviewMove {
    seat: usize,
    cards: Vec<String>, // empty for a pass
}

/// Seats count from the player who asked (0), in turn order.
#[derive(Debug, Serialize)]
pub struct GameReviewResponse {
    players: Vec<ReviewPlayer>,
    /// The asking player's cards. Opponents' cards only show as they are played.
    starting_hand: Vec<String>,
    /// Every move of the game; move `sequence` is at index `sequence - 1`.
    moves: Vec<ReviewMove>,
    /// The player's turns with more than one legal move.
    turns: Vec<ReviewedTurn>,
}

/// GET /games/:game_id/review
///
/// The whole game with the Expert's move on each of the player's turns. Fast: win chances come
/// from `get_turn_review`. 409 means the game can never be reviewed; 503 means try again later.
#[instrument(skip(state, claims))]
pub async fn get_game_review(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Path(game_id): Path<String>,
) -> Result<Json<GameReviewResponse>, AppError> {
    let (game, player_uuid, positions) = replay(&state, &claims, &game_id).await?;
    let ReplayResponse { turns } =
        ask_bot_service(REPLAY_PATH, &ReplayRequest { positions }).await?;
    Ok(Json(describe_game(&game, &player_uuid, turns)))
}

/// GET /games/:game_id/review/:sequence
///
/// Win chances of the player's move and the Expert's on one turn. Takes up to a few seconds.
#[instrument(skip(state, claims))]
pub async fn get_turn_review(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Path((game_id, sequence)): Path<(String, u32)>,
) -> Result<Json<TurnReviewResponse>, AppError> {
    let (_, _, positions) = replay(&state, &claims, &game_id).await?;
    let position = positions
        .into_iter()
        .find(|position| position.sequence() == sequence)
        .ok_or_else(|| AppError::NotFound("That was not your turn".to_string()))?
        .without_hidden_cards();
    let request = CompareRequest {
        review_id: &game_id,
        position,
    };
    Ok(Json(ask_bot_service(COMPARE_PATH, &request).await?))
}

/// GET /player/me/tendencies
///
/// The kinds of mistakes the player makes, from their latest games. Takes several seconds.
#[instrument(skip(state, claims))]
pub async fn get_my_tendencies(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Query(query): Query<TendenciesQuery>,
) -> Result<Json<TendenciesResponse>, AppError> {
    let player_uuid = player_uuid(&state, &claims).await?;
    let games: Vec<_> = state
        .stats_service
        .get_latest_completed_games_for_player(&player_uuid, TENDENCY_GAMES, query.filter)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to get recent games: {}", e)))?
        .into_iter()
        .filter_map(|game| {
            // Games from before starting hands were stored cannot be replayed.
            let turns = replayed_turns(&game, &player_uuid).ok()?;
            Some(GameToScan {
                review_id: game.game_id,
                positions: turns
                    .into_iter()
                    .map(ReviewPosition::without_hidden_cards)
                    .collect(),
            })
        })
        .collect();
    if games.is_empty() {
        return Ok(Json(TendenciesResponse::default()));
    }
    let games_to_check = games.len();
    let tendencies: TendenciesResponse =
        ask_bot_service(TENDENCIES_PATH, &TendenciesRequest { games }).await?;
    Ok(Json(TendenciesResponse {
        games_to_check,
        ..tendencies
    }))
}

async fn player_uuid(state: &AppState, claims: &SessionClaims) -> Result<String, AppError> {
    state
        .session_service
        .get_player_uuid_by_session(&claims.session_id)
        .await?
        .ok_or_else(|| AppError::Unauthorized("No player UUID for session".to_string()))
}

fn replayed_turns(
    game: &CompletedGameDetailResponse,
    player_uuid: &str,
) -> Result<Vec<ReviewPosition>, ReplayError> {
    player_turns(game, player_uuid).inspect_err(|e| {
        if *e != ReplayError::MissingHands {
            error!(error = %e, game_id = %game.game_id, "Completed game does not replay");
        }
    })
}

async fn replay(
    state: &AppState,
    claims: &SessionClaims,
    game_id: &str,
) -> Result<(CompletedGameDetailResponse, String, Vec<ReviewPosition>), AppError> {
    let player_uuid = player_uuid(state, claims).await?;

    let game = state
        .stats_service
        .get_completed_game_for_player(&player_uuid, game_id)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to get completed game: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Completed game not found".to_string()))?;

    let positions = replayed_turns(&game, &player_uuid)
        .map_err(|_| AppError::Conflict("This game can't be reviewed.".to_string()))?;
    Ok((game, player_uuid, positions))
}

fn describe_game(
    game: &CompletedGameDetailResponse,
    player_uuid: &str,
    turns: Vec<ReviewedTurn>,
) -> GameReviewResponse {
    let seats = seats_from(game, player_uuid);
    let players: Vec<_> = seats
        .iter()
        .filter_map(|uuid| game.players.iter().find(|p| p.player_uuid == *uuid))
        .collect();
    let moves = game
        .moves
        .iter()
        .filter_map(|mv| {
            Some(ReviewMove {
                seat: seats.iter().position(|uuid| *uuid == mv.player_uuid)?,
                cards: mv.cards.iter().map(|card| card.to_string()).collect(),
            })
        })
        .collect();
    GameReviewResponse {
        starting_hand: players
            .first()
            .and_then(|player| player.starting_hand.as_ref())
            .map(|hand| hand.iter().map(|card| card.to_string()).collect())
            .unwrap_or_default(),
        players: players
            .into_iter()
            .map(|player| ReviewPlayer {
                player_uuid: player.player_uuid.clone(),
                display_name: player.display_name.clone(),
                is_bot: player.is_bot,
            })
            .collect(),
        moves,
        turns,
    }
}

async fn ask_bot_service<Q: Serialize, R: DeserializeOwned>(
    path: &str,
    request: &Q,
) -> Result<R, AppError> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    let send = async {
        let url =
            build_bot_service_url_from_env(path).ok_or("AI_BOT_SERVICE_URL is not configured")?;
        CLIENT
            .get_or_init(Client::new)
            .post(url)
            .timeout(REVIEW_TIMEOUT)
            .json(request)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())
    };
    send.await.map_err(|e: String| {
        warn!(error = %e, path, "Game review failed");
        AppError::ServiceUnavailable("Reviews are unavailable right now.".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tendencies_name_the_game_by_its_id() {
        let answer = serde_json::json!({
            "strategy_id": "balanced_v1",
            "games": [{"review_id": "g1", "turns": 9, "mistakes": [{"sequence": 5, "tag": "spent_two", "cost": 1.5}]}],
            "situations": [{"situation": "lead", "turns": 9, "mistakes": 1}],
        });
        let tendencies: TendenciesResponse = serde_json::from_value(answer).unwrap();
        let sent = serde_json::to_value(tendencies).unwrap();
        assert_eq!(sent["games"][0]["game_id"], "g1");
        assert_eq!(sent["games_to_check"], 0); // filled in by the handler
        assert_eq!(sent["games"][0]["mistakes"][0]["tag"], "spent_two");
        assert_eq!(sent["situations"][0]["situation"], "lead");
    }
}
