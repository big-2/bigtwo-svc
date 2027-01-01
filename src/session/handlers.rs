use std::time::Instant;

use axum::{extract::State, response::Json, routing::post, Extension, Router};
use serde_json::{json, Value};
use tracing::{info, instrument, warn};

use super::{
    link::{normalize, LinkError, CODE_LIFETIME},
    types::{LinkRequest, SessionClaims, SetAvatarRequest},
};
use crate::{
    event::RoomEvent,
    shared::{AppError, AppState},
};

/// Creates a new user session
#[instrument(skip(state))]
pub async fn create_session(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    info!("Creating new session");

    let session_response = state.session_service.create_session().await?;

    info!(
        username = %session_response.username,
        session_id_length = session_response.session_id.len(),
        "Session created successfully"
    );

    Ok(Json(json!({
        "session_id": session_response.session_id,
        "username": session_response.username
    })))
}

/// Validates the current session without side effects
/// This endpoint is specifically for session validation - no business logic
#[instrument(skip(state))]
pub async fn validate_session(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
) -> Result<Json<Value>, AppError> {
    // If we reach here, the session is valid (middleware already validated it)
    let avatar = state.session_service.get_avatar(&claims.session_id).await;

    Ok(Json(json!({
        "valid": true,
        "username": claims.username,
        "session_id": claims.session_id,
        "avatar": avatar
    })))
}

/// Saves the player's avatar and tells the room they are in, if any
///
/// POST /session/avatar
#[instrument(skip(state))]
pub async fn set_avatar(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Json(request): Json<SetAvatarRequest>,
) -> Result<Json<Value>, AppError> {
    state
        .session_service
        .set_avatar(&claims.session_id, &request.avatar)
        .await?;

    if let Some(room) = state
        .room_service
        .get_current_room_for_player(&claims.session_id)
        .await?
    {
        state
            .event_bus
            .emit_to_room(
                &room.id,
                RoomEvent::PlayerAvatarChanged {
                    player: claims.session_id,
                },
            )
            .await;
    }

    Ok(Json(json!({ "avatar": request.avatar })))
}

/// The routes for linking devices, apart from `main` so that tests use the same router.
pub fn link_routes(app_state: AppState) -> Router<AppState> {
    Router::new()
        .route("/session/link-code", post(create_link_code))
        .route("/session/link", post(link_device))
        .route_layer(axum::middleware::from_fn_with_state(
            app_state,
            super::jwt_auth,
        ))
}

/// POST /session/link-code
#[instrument(skip(state, claims))]
async fn create_link_code(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
) -> Json<Value> {
    let code = state
        .session_service
        .link_codes()
        .create(&claims.session_id, Instant::now());
    Json(json!({ "code": code, "expires_in": CODE_LIFETIME.as_secs() }))
}

/// POST /session/link
///
/// The caller joins the player who made the code. Their games move over and their own session
/// ends.
#[instrument(skip(state, claims, request))]
async fn link_device(
    State(state): State<AppState>,
    Extension(claims): Extension<SessionClaims>,
    Json(request): Json<LinkRequest>,
) -> Result<Json<Value>, AppError> {
    let caller = claims.session_id;
    let code = normalize(&request.code);
    let codes = state.session_service.link_codes();
    let unknown = || AppError::NotFound("That code is wrong or has expired.".to_string());

    let entry = codes
        .find(&caller, &code, Instant::now())
        .map_err(|error| match error {
            LinkError::UnknownCode => unknown(),
            LinkError::TooManyTries => {
                AppError::BadRequest("Too many tries. Wait a few minutes.".to_string())
            }
        })?;
    let player = entry.player_id.clone();
    if player == caller {
        return Err(AppError::BadRequest(
            "That code is from this device.".to_string(),
        ));
    }
    if state
        .room_service
        .get_current_room_for_player(&caller)
        .await?
        .is_some()
    {
        return Err(AppError::Conflict(
            "Leave your room before using a code.".to_string(),
        ));
    }
    let (session, avatar) = state
        .session_service
        .token_for(&player)
        .await?
        .ok_or_else(unknown)?;

    if !codes.take(&code) {
        return Err(unknown());
    }
    let merged = async {
        state
            .feedback_service
            .merge_player(&caller, &player)
            .await?;
        state
            .stats_service
            .merge_player(&caller, &player)
            .await
            .map_err(|e| AppError::DatabaseError(format!("Failed to move games: {}", e)))
    };
    if let Err(error) = merged.await {
        codes.put_back(&code, entry);
        return Err(error);
    }
    // The games have moved, so the device gets its token even if this fails.
    if let Err(error) = state.session_service.revoke_session(&caller).await {
        warn!(%error, "Failed to end the session of a linked device");
    }

    Ok(Json(json!({
        "session_id": session.session_id,
        "username": session.username,
        "avatar": avatar
    })))
}

/// Returns the total number of players currently online
#[instrument(skip(state))]
pub async fn get_online_count(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let count = state.connection_manager.count_online_players().await;

    Ok(Json(json!({
        "online_players": count
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::repository::InMemorySessionRepository;
    use crate::shared::test_utils::AppStateBuilder;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        Router,
    };
    use std::sync::Arc;
    use tower::ServiceExt; // for `oneshot`

    #[tokio::test]
    async fn test_create_session_handler() {
        // Create app state with real session repository, dummy room repository
        let session_repository = Arc::new(InMemorySessionRepository::new());
        let app_state = AppStateBuilder::new()
            .with_session_repository(session_repository)
            .build_with_test_defaults();

        // Create router with our handler
        let app = Router::new()
            .route("/session", axum::routing::post(create_session))
            .with_state(app_state);

        // Create a request
        let request = Request::builder()
            .method("POST")
            .uri("/session")
            .body(Body::empty())
            .unwrap();

        // Call the handler
        let response = app.oneshot(request).await.unwrap();

        // Assert response
        assert_eq!(response.status(), StatusCode::OK);

        // Parse response body
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let session_response: Value = serde_json::from_slice(&body).unwrap();

        // Verify session response
        assert!(!session_response["session_id"].as_str().unwrap().is_empty());
        assert!(!session_response["username"].as_str().unwrap().is_empty());
        assert!(session_response["username"].as_str().unwrap().contains('-')); // Pet names have dashes
    }

    #[tokio::test]
    async fn test_set_avatar_handler() {
        let app_state = AppStateBuilder::new()
            .with_session_repository(Arc::new(InMemorySessionRepository::new()))
            .build_with_test_defaults();
        let token = app_state
            .session_service
            .create_session()
            .await
            .unwrap()
            .session_id;
        let app = Router::new()
            .route("/session/avatar", axum::routing::post(set_avatar))
            .route("/session/validate", axum::routing::get(validate_session))
            .layer(axum::middleware::from_fn_with_state(
                app_state.clone(),
                crate::session::jwt_auth,
            ))
            .with_state(app_state);

        let post = |token: Option<&str>, avatar: &str| {
            let mut request = Request::builder()
                .method("POST")
                .uri("/session/avatar")
                .header("Content-Type", "application/json");
            if let Some(token) = token {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            request
                .body(Body::from(json!({ "avatar": avatar }).to_string()))
                .unwrap()
        };

        for (token, avatar, expected) in [
            (None, "dragon", StatusCode::UNAUTHORIZED),
            (Some(token.as_str()), "Not A Slug", StatusCode::BAD_REQUEST),
            (Some(token.as_str()), "dragon", StatusCode::OK),
        ] {
            let response = app.clone().oneshot(post(token, avatar)).await.unwrap();
            assert_eq!(response.status(), expected);
        }

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/session/validate")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["avatar"], "dragon");
    }
}
