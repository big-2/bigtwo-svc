use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    middleware,
    routing::{delete, get},
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    bot::types::BotPlayer,
    session::{self, SessionClaims},
    shared::{AppError, AppState},
    stats::{
        offline::OfflineGame, CompletedGameDetailResponse, PlayerProfileStatsResponse,
        PlayerRecentGamesResponse, StatsGameFilter,
    },
};

#[derive(Debug, Deserialize)]
pub struct StatsQuery {
    #[serde(default)]
    pub filter: StatsGameFilter,
}

#[derive(Debug, Deserialize)]
pub struct RecentGamesQuery {
    pub limit: Option<u32>,
    pub before: Option<DateTime<Utc>>,
    #[serde(default)]
    pub filter: StatsGameFilter,
}

pub async fn get_my_stats(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Query(query): Query<StatsQuery>,
) -> Result<Json<PlayerProfileStatsResponse>, AppError> {
    let player_uuid = state
        .session_service
        .get_player_uuid_by_session(&claims.session_id)
        .await?
        .ok_or_else(|| AppError::Unauthorized("No player UUID for session".to_string()))?;

    let stats = state
        .stats_service
        .get_player_profile_stats(&player_uuid, &claims.username, query.filter)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to get player stats: {}", e)))?;

    let stats = stats.unwrap_or_else(|| empty_player_profile(&player_uuid, &claims.username));

    Ok(Json(stats))
}

pub async fn get_my_recent_games(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Query(query): Query<RecentGamesQuery>,
) -> Result<Json<PlayerRecentGamesResponse>, AppError> {
    let player_uuid = state
        .session_service
        .get_player_uuid_by_session(&claims.session_id)
        .await?
        .ok_or_else(|| AppError::Unauthorized("No player UUID for session".to_string()))?;

    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let mut games = state
        .stats_service
        .get_recent_games_for_player(&player_uuid, limit, query.before, query.filter)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to get recent games: {}", e)))?;

    populate_recent_game_display_names(&state, &player_uuid, &claims.username, &mut games).await;

    Ok(Json(games))
}

pub async fn get_completed_game(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Path(game_id): Path<String>,
) -> Result<Json<CompletedGameDetailResponse>, AppError> {
    let player_uuid = state
        .session_service
        .get_player_uuid_by_session(&claims.session_id)
        .await?
        .ok_or_else(|| AppError::Unauthorized("No player UUID for session".to_string()))?;

    let mut game = state
        .stats_service
        .get_completed_game_for_player(&player_uuid, &game_id)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to get completed game: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Completed game not found".to_string()))?;

    populate_completed_game_display_names(&state, &player_uuid, &claims.username, &mut game).await;

    Ok(Json(game))
}

const MAX_UPLOAD: usize = 20;
const MAX_OFFLINE_PAGE: u32 = 50;

/// Offline games and account deletion, apart from `main` so that tests use the same router.
pub fn routes(app_state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/player/me/offline-games",
            get(get_offline_games).post(upload_offline_games),
        )
        .route("/player/me", delete(delete_me))
        .route_layer(middleware::from_fn_with_state(app_state, session::jwt_auth))
}

#[derive(Deserialize)]
struct UploadRequest {
    /// Read one by one, so that a malformed game does not fail the others.
    games: Vec<Value>,
}

#[derive(Serialize)]
struct UploadResult {
    id: String,
    status: &'static str,
}

#[derive(Serialize)]
struct UploadResponse {
    results: Vec<UploadResult>,
}

/// POST /player/me/offline-games
async fn upload_offline_games(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Json(request): Json<UploadRequest>,
) -> Result<Json<UploadResponse>, AppError> {
    if !(1..=MAX_UPLOAD).contains(&request.games.len()) {
        return Err(AppError::BadRequest(format!(
            "Send 1 to {MAX_UPLOAD} games."
        )));
    }
    let mut results = Vec::with_capacity(request.games.len());
    for value in request.games {
        let id = value["id"].as_str().unwrap_or_default().to_string();
        let saved = match serde_json::from_value::<OfflineGame>(value) {
            Ok(game) => state
                .stats_service
                .record_offline_game(&claims.session_id, &claims.username, &game)
                .await
                .map_err(|e| AppError::DatabaseError(format!("Failed to save game: {}", e)))?,
            Err(_) => false,
        };
        let status = if saved { "saved" } else { "rejected" };
        results.push(UploadResult { id, status });
    }
    Ok(Json(UploadResponse { results }))
}

#[derive(Deserialize)]
struct OfflineGamesQuery {
    before: Option<DateTime<Utc>>,
    limit: Option<u32>,
}

#[derive(Serialize)]
struct OfflineGamesResponse {
    games: Vec<OfflineGame>,
    next_before: Option<DateTime<Utc>>,
}

/// GET /player/me/offline-games
async fn get_offline_games(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Query(query): Query<OfflineGamesQuery>,
) -> Result<Json<OfflineGamesResponse>, AppError> {
    let limit = query
        .limit
        .unwrap_or(MAX_OFFLINE_PAGE)
        .clamp(1, MAX_OFFLINE_PAGE);
    let (games, next_before) = state
        .stats_service
        .get_offline_games(&claims.session_id, limit, query.before)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to get offline games: {}", e)))?;
    Ok(Json(OfflineGamesResponse { games, next_before }))
}

/// DELETE /player/me
async fn delete_me(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
) -> Result<StatusCode, AppError> {
    let player = claims.session_id;
    if state
        .room_service
        .get_current_room_for_player(&player)
        .await?
        .is_some()
    {
        return Err(AppError::Conflict(
            "Leave your room before deleting your data.".to_string(),
        ));
    }
    // The session goes last, so that a failure can be tried again.
    state.feedback_service.delete_player(&player).await?;
    state
        .stats_service
        .delete_player(&player)
        .await
        .map_err(|e| AppError::DatabaseError(format!("Failed to delete games: {}", e)))?;
    state.session_service.revoke_session(&player).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn empty_player_profile(player_uuid: &str, display_name: &str) -> PlayerProfileStatsResponse {
    PlayerProfileStatsResponse {
        player_uuid: player_uuid.to_string(),
        display_name: display_name.to_string(),
        summary: Default::default(),
        play_style: Default::default(),
        splits: Default::default(),
        recent_form: Default::default(),
    }
}

async fn populate_recent_game_display_names(
    state: &AppState,
    current_player_uuid: &str,
    current_display_name: &str,
    games: &mut PlayerRecentGamesResponse,
) {
    for game in &mut games.games {
        for opponent in &mut game.opponents {
            populate_display_name_if_missing(
                state,
                &opponent.player_uuid,
                current_player_uuid,
                current_display_name,
                &mut opponent.display_name,
            )
            .await;
        }
    }
}

async fn populate_completed_game_display_names(
    state: &AppState,
    current_player_uuid: &str,
    current_display_name: &str,
    game: &mut CompletedGameDetailResponse,
) {
    for player in &mut game.players {
        populate_display_name_if_missing(
            state,
            &player.player_uuid,
            current_player_uuid,
            current_display_name,
            &mut player.display_name,
        )
        .await;
    }

    for mv in &mut game.moves {
        populate_display_name_if_missing(
            state,
            &mv.player_uuid,
            current_player_uuid,
            current_display_name,
            &mut mv.display_name,
        )
        .await;
    }
}

async fn populate_display_name_if_missing(
    state: &AppState,
    player_uuid: &str,
    current_player_uuid: &str,
    current_display_name: &str,
    display_name: &mut Option<String>,
) {
    if display_name.is_none() {
        *display_name = Some(
            resolve_player_display_name(
                state,
                player_uuid,
                current_player_uuid,
                current_display_name,
            )
            .await,
        );
    }
}

async fn resolve_player_display_name(
    state: &AppState,
    player_uuid: &str,
    current_player_uuid: &str,
    current_display_name: &str,
) -> String {
    if player_uuid == current_player_uuid {
        return current_display_name.to_string();
    }

    if let Some(display_name) = state
        .session_service
        .get_playername_by_uuid(player_uuid)
        .await
    {
        return display_name;
    }

    fallback_player_display_name(player_uuid)
}

fn fallback_player_display_name(player_uuid: &str) -> String {
    let is_bot = BotPlayer::is_bot_uuid(player_uuid);
    let prefix = if is_bot { "Bot" } else { "Player" };
    let trimmed = player_uuid.strip_prefix("bot-").unwrap_or(player_uuid);
    let short_id: String = trimmed.chars().take(8).collect();

    if short_id.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix} {short_id}")
    }
}
