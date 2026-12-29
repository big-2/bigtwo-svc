use std::{sync::OnceLock, time::Duration};

use axum::{
    extract::{Path, State},
    Extension, Json,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{error, instrument, warn};

use super::replay::{player_turns, ReplayError, ReviewPosition};
use crate::{
    bot::ai_strategy::build_review_url_from_env,
    session::SessionClaims,
    shared::{AppError, AppState},
};

/// Reviews play out thousands of games, so they need far longer than a bot's move.
const REVIEW_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Serialize)]
struct ReviewRequest<'a> {
    review_id: &'a str,
    positions: Vec<ReviewPosition>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MoveEstimate {
    cards: Vec<String>,
    win_chance: f64,
    cards_left: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Mistake {
    sequence: u32,
    hand_cards: Vec<String>,
    table_cards: Vec<String>,
    opponent_card_counts: Vec<u8>,
    played: MoveEstimate,
    better: MoveEstimate,
    reasons: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GameReviewResponse {
    choices: u32,
    matched: u32,
    close: u32,
    mistake_count: u32,
    playouts: u32,
    mistakes: Vec<Mistake>,
}

/// GET /games/:game_id/review
///
/// 409 means the game can never be reviewed; 503 means try again later.
#[instrument(skip(state, claims))]
pub async fn get_game_review(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Path(game_id): Path<String>,
) -> Result<Json<GameReviewResponse>, AppError> {
    let player_uuid = state
        .session_service
        .get_player_uuid_by_session(&claims.session_id)
        .await?
        .ok_or_else(|| AppError::Unauthorized("No player UUID for session".to_string()))?;

    let game = state
        .stats_service
        .get_completed_game_for_player(&player_uuid, &game_id)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to get completed game: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Completed game not found".to_string()))?;

    let positions = player_turns(&game, &player_uuid).map_err(|e| {
        if e != ReplayError::MissingHands {
            error!(error = %e, "Completed game does not replay");
        }
        AppError::Conflict("This game can't be reviewed.".to_string())
    })?;

    let review = request_review(&ReviewRequest {
        review_id: &game_id,
        positions,
    })
    .await
    .map_err(|e| {
        warn!(error = %e, "Game review failed");
        AppError::ServiceUnavailable("Reviews are unavailable right now.".to_string())
    })?;

    Ok(Json(review))
}

async fn request_review(request: &ReviewRequest<'_>) -> Result<GameReviewResponse, String> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    let url = build_review_url_from_env().ok_or("AI_BOT_SERVICE_URL is not configured")?;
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
}
