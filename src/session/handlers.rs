use axum::{extract::State, response::Json, Extension};
use serde_json::{json, Value};
use tracing::{info, instrument};

use super::types::{SessionClaims, SetAvatarRequest};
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
