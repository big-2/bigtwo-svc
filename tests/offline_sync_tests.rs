//! HTTP tests for offline games, linking and deletion, through the router `main.rs` serves.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use bigtwo::{
    game::GameService,
    player,
    room::{
        activity_room_subscriber::ActivityRoomSubscriber, activity_tracker::ActivityTracker,
        repository::InMemoryRoomRepository, service::RoomService,
    },
    session::{self, repository::InMemorySessionRepository, service::SessionService},
    shared::AppState,
    user::mapping_service::InMemoryPlayerMappingService,
    websockets::InMemoryConnectionManager,
    RoomModel, RoomRepository,
};
use serde_json::{json, Value};
use tower::ServiceExt;

struct TestApp {
    router: Router,
    state: AppState,
    rooms: Arc<InMemoryRoomRepository>,
}

struct Player {
    token: String,
    id: String,
}

impl TestApp {
    fn new() -> Self {
        let player_mapping = Arc::new(InMemoryPlayerMappingService::new());
        let room_repository = Arc::new(InMemoryRoomRepository::new());
        let state = AppState::builder()
            .with_session_service(Arc::new(SessionService::new(
                Arc::new(InMemorySessionRepository::new()),
                player_mapping.clone(),
            )))
            .with_player_mapping(player_mapping.clone())
            .with_room_service(Arc::new(RoomService::new(room_repository.clone())))
            .with_connection_manager(Arc::new(InMemoryConnectionManager::new()))
            .with_game_service(Arc::new(GameService::new(player_mapping)))
            .with_activity_subscriber(Arc::new(ActivityRoomSubscriber::new(Arc::new(
                ActivityTracker::new(room_repository.clone()),
            ))))
            .build()
            .expect("test AppState should build");
        let router = player::routes(state.clone())
            .merge(session::link_routes(state.clone()))
            .with_state(state.clone());
        Self {
            router,
            state,
            rooms: room_repository,
        }
    }

    async fn player(&self) -> Player {
        let token = self
            .state
            .session_service
            .create_session()
            .await
            .unwrap()
            .session_id;
        let id = self.id_of(&token).await.unwrap();
        Player { token, id }
    }

    async fn id_of(&self, token: &str) -> Option<String> {
        let claims = self.state.session_service.validate_session(token).await;
        claims.ok().map(|claims| claims.session_id)
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        player: Option<&Player>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(player) = player {
            request = request.header(header::AUTHORIZATION, format!("Bearer {}", player.token));
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        let response = self.router.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    async fn upload(&self, player: &Player, games: &[Value]) -> (StatusCode, Value) {
        let body = json!({ "games": games });
        self.call("POST", "/player/me/offline-games", Some(player), Some(body))
            .await
    }

    async fn offline_games(&self, player: &Player) -> Vec<Value> {
        let (status, body) = self
            .call("GET", "/player/me/offline-games", Some(player), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        body["games"].as_array().unwrap().clone()
    }

    async fn link_code(&self, player: &Player) -> String {
        let (status, body) = self
            .call("POST", "/session/link-code", Some(player), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["expires_in"], 600);
        body["code"].as_str().unwrap().to_string()
    }

    async fn link(&self, player: &Player, code: &str) -> (StatusCode, Value) {
        let body = json!({ "code": code });
        self.call("POST", "/session/link", Some(player), Some(body))
            .await
    }

    async fn join_a_room(&self, player: &Player) {
        let room = RoomModel::new(player.id.clone());
        self.rooms.create_room(&room).await.unwrap();
        self.rooms
            .try_join_room(&room.id, &player.id)
            .await
            .unwrap();
    }
}

/// Games finished by the TypeScript engine of the web client, with the result it got.
fn fixture() -> Vec<Value> {
    serde_json::from_str(include_str!("fixtures/offline_games.json")).unwrap()
}

#[tokio::test]
async fn every_route_needs_a_session() {
    let app = TestApp::new();
    for (method, uri) in [
        ("GET", "/player/me/offline-games"),
        ("POST", "/player/me/offline-games"),
        ("DELETE", "/player/me"),
        ("POST", "/session/link-code"),
        ("POST", "/session/link"),
    ] {
        let (status, _) = app.call(method, uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
}

#[tokio::test]
async fn uploads_games_and_lists_them() {
    let app = TestApp::new();
    let player = app.player().await;
    let good = fixture()[0]["upload"].clone();
    let mut bad_card = fixture()[1]["upload"].clone();
    bad_card["hands"][0][0] = json!("ZZ");
    let mut bad_shape = fixture()[2]["upload"].clone();
    bad_shape["finished_at"] = json!("yesterday");
    let mut bad_id = fixture()[3]["upload"].clone();
    bad_id["id"] = json!("not-a-uuid");

    let games = [bad_card.clone(), good.clone(), bad_shape, bad_id, json!(7)];
    let (status, body) = app.upload(&player, &games).await;
    assert_eq!(status, StatusCode::OK);
    let statuses: Vec<_> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| {
            (
                result["id"].as_str().unwrap(),
                result["status"].as_str().unwrap(),
            )
        })
        .collect();
    let id = |game: &Value| game["id"].as_str().unwrap().to_string();
    assert_eq!(statuses[0], (id(&games[0]).as_str(), "rejected"));
    assert_eq!(statuses[1], (id(&good).as_str(), "saved"));
    assert_eq!(statuses[2].1, "rejected");
    assert_eq!(statuses[3], ("not-a-uuid", "rejected"));
    assert_eq!(statuses[4], ("", "rejected"));

    let listed = app.offline_games(&player).await;
    assert_eq!(listed.len(), 1);
    for field in ["id", "level", "hands", "moves"] {
        assert_eq!(listed[0][field], good[field], "{field}");
    }
    assert!(app.offline_games(&app.player().await).await.is_empty());

    for count in [0, 21] {
        let (status, _) = app.upload(&player, &vec![good.clone(); count]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{count} games");
    }
}

#[tokio::test]
async fn the_server_agrees_with_the_client_engine() {
    let app = TestApp::new();
    let player = app.player().await;
    let games = fixture();
    assert!(games.len() >= 30);
    for chunk in games.chunks(20) {
        let uploads: Vec<_> = chunk.iter().map(|game| game["upload"].clone()).collect();
        let (status, body) = app.upload(&player, &uploads).await;
        assert_eq!(status, StatusCode::OK);
        for result in body["results"].as_array().unwrap() {
            assert_eq!(result["status"], "saved", "{}", result["id"]);
        }
    }
    for game in &games {
        let stored = app
            .state
            .stats_service
            .get_completed_game_for_player(
                &player.id,
                &format!("offline-{}", game["upload"]["id"].as_str().unwrap()),
            )
            .await
            .unwrap()
            .unwrap();
        let names = ["", "Bot 1", "Bot 2", "Bot 3"];
        for (seat, name) in names.iter().enumerate() {
            let found = stored
                .players
                .iter()
                .find(|p| match seat {
                    0 => p.player_uuid == player.id,
                    _ => p.display_name.as_deref() == Some(*name),
                })
                .unwrap();
            assert_eq!(json!(found.cards_remaining), game["cards_left"][seat]);
            assert_eq!(found.won, game["winner"] == json!(seat));
        }
    }
}

#[tokio::test]
async fn links_a_second_device() {
    let app = TestApp::new();
    let (first, second) = (app.player().await, app.player().await);
    app.state
        .session_service
        .set_avatar(&first.id, "dragon")
        .await
        .unwrap();
    app.upload(&second, &[fixture()[0]["upload"].clone()]).await;

    let code = app.link_code(&first).await;
    let (status, _) = app.link(&first, &code).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "own code");
    let (status, _) = app.link(&second, "AAAA-AAAA").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = app
        .link(&second, &code.to_lowercase().replace('-', " "))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["avatar"], "dragon");
    let token = body["session_id"].as_str().unwrap().to_string();
    assert_eq!(app.id_of(&token).await, Some(first.id.clone()));
    assert_eq!(app.id_of(&second.token).await, None);
    assert_eq!(app.offline_games(&first).await.len(), 1);

    let (status, _) = app.link(&app.player().await, &code).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a code works once");
}

#[tokio::test]
async fn a_device_in_a_room_cannot_link_and_keeps_the_code_usable() {
    let app = TestApp::new();
    let (first, seated, free) = (app.player().await, app.player().await, app.player().await);
    app.join_a_room(&seated).await;
    let code = app.link_code(&first).await;
    let (status, body) = app.link(&seated, &code).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "Leave your room before using a code.");
    assert_eq!(app.link(&free, &code).await.0, StatusCode::OK);
}

#[tokio::test]
async fn limits_wrong_codes() {
    let app = TestApp::new();
    let (first, guesser) = (app.player().await, app.player().await);
    let code = app.link_code(&first).await;
    for _ in 0..10 {
        let (status, _) = app.link(&guesser, "AAAA-AAAA").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (status, body) = app.link(&guesser, &code).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "Too many tries. Wait a few minutes.");
}

#[tokio::test]
async fn deletes_the_player() {
    let app = TestApp::new();
    let seated = app.player().await;
    app.join_a_room(&seated).await;
    let (status, _) = app.call("DELETE", "/player/me", Some(&seated), None).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let player = app.player().await;
    app.upload(&player, &[fixture()[0]["upload"].clone()]).await;
    let code = app.link_code(&player).await;
    let (status, _) = app.call("DELETE", "/player/me", Some(&player), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(app.id_of(&player.token).await, None);
    let games = app
        .state
        .stats_service
        .get_offline_games(&player.id, 50, None)
        .await
        .unwrap();
    assert!(games.0.is_empty());
    let (status, _) = app.link(&app.player().await, &code).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
