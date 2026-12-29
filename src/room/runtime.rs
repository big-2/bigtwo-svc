//! Brings a stored room to life in this process: bots, player names and the event
//! listeners that make it respond. Rooms are restored on first use after a restart.

use std::collections::HashSet;

use tokio::sync::Mutex;
use tracing::{debug, info};

use crate::{
    bot::{types::BotPlayer, BotRoomSubscriber},
    event::{RoomEvent, RoomEventHandler, RoomSubscription},
    game::GameEventRoomSubscriber,
    shared::{AppError, AppState},
    stats::service::StatsRoomSubscriber,
    websockets::WebSocketRoomSubscriber,
};
use std::sync::Arc;

#[derive(Default)]
pub struct RoomRuntime {
    /// Held while activating a room, so its listeners are only ever started once.
    activation: Mutex<()>,
    /// Restored rooms whose game still has to be set moving again.
    awaiting_resume: Mutex<HashSet<String>>,
}

impl AppState {
    /// Make sure a room is live in this process, restoring it from storage if needed.
    /// Returns false when the room does not exist.
    pub async fn ensure_room_active(&self, room_id: &str) -> Result<bool, AppError> {
        let _activation = self.room_runtime.activation.lock().await;

        // Every path that deletes a room also removes its event channel.
        if self.event_bus.has_room(room_id).await {
            return Ok(true);
        }
        let Some(room) = self.room_service.get_room(room_id).await? else {
            return Ok(false);
        };

        let bots = self
            .bot_manager
            .restore_bots(room_id, room.get_player_uuids())
            .await?;
        for bot in &bots {
            if let Err(e) = self
                .player_mapping
                .register_player(bot.uuid.clone(), bot.name.clone())
                .await
            {
                debug!(bot_uuid = %bot.uuid, error = %e, "Bot name already registered");
            }
        }
        for uuid in room.get_player_uuids() {
            if !BotPlayer::is_bot_uuid(uuid) {
                // Loads the name and avatar from the stored session into the player mapping
                self.session_service.get_playername_by_uuid(uuid).await;
            }
        }

        let has_game = self.game_service.recover_game(room_id).await?.is_some();
        if has_game {
            self.room_runtime
                .awaiting_resume
                .lock()
                .await
                .insert(room_id.to_string());
        }

        self.start_room_listeners(room_id).await;
        info!(room_id = %room_id, bots = bots.len(), has_game, "Room active");
        Ok(true)
    }

    /// Set a restored game moving again once a player is there to see it. The event that
    /// would have prompted the next step was lost with the old process.
    pub async fn resume_restored_game(&self, room_id: &str) {
        let was_waiting = self
            .room_runtime
            .awaiting_resume
            .lock()
            .await
            .remove(room_id);
        if !was_waiting {
            return;
        }
        let Some(game) = self.game_service.get_game(room_id).await else {
            return;
        };

        let winner = game.players().iter().find(|p| p.cards.is_empty());
        let event = if let Some(winner) = winner {
            // Stopped between the winning move and its cleanup. Recording is idempotent.
            RoomEvent::GameWon {
                winner: winner.uuid.clone(),
                winning_hand: game.last_played_cards(),
                game: game.clone(),
            }
        } else if BotPlayer::is_bot_uuid(&game.current_player_turn()) {
            RoomEvent::TurnChanged {
                player: game.current_player_turn(),
            }
        } else {
            return;
        };
        info!(room_id = %room_id, "Resuming restored game");
        self.event_bus.emit_to_room(room_id, event).await;
    }

    async fn start_room_listeners(&self, room_id: &str) {
        let listeners: [Arc<dyn RoomEventHandler>; 5] = [
            Arc::new(WebSocketRoomSubscriber::new(
                Arc::clone(&self.room_service),
                Arc::clone(&self.connection_manager),
                Arc::clone(&self.game_service),
                Arc::clone(&self.player_mapping),
                self.event_bus.clone(),
                Arc::clone(&self.bot_manager),
                Arc::clone(&self.stats_service),
            )),
            Arc::new(GameEventRoomSubscriber::new(
                Arc::clone(&self.game_service),
                self.event_bus.clone(),
            )),
            Arc::new(BotRoomSubscriber::new(
                Arc::clone(&self.bot_manager),
                Arc::clone(&self.game_service),
                self.event_bus.clone(),
            )),
            Arc::new(StatsRoomSubscriber::new(
                Arc::clone(&self.stats_service),
                Arc::clone(&self.room_service),
                self.event_bus.clone(),
            )),
            Arc::clone(&self.activity_subscriber),
        ];
        for listener in listeners {
            // The task ends by itself when the room's event channel is removed
            drop(
                RoomSubscription::new(room_id.to_string(), listener, self.event_bus.clone())
                    .start()
                    .await,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bot::{
            repository::PostgresBotRepository,
            types::{BotDifficulty, BotStrategy},
            BotManager,
        },
        game::{repository::PostgresGameRepository, Card, GameService},
        room::{
            activity_room_subscriber::ActivityRoomSubscriber, activity_tracker::ActivityTracker,
            postgres_repository::PostgresRoomRepository, service::RoomService,
            types::RoomCreateRequest,
        },
        session::{
            models::SessionModel,
            repository::{PostgresSessionRepository, SessionRepository},
            service::SessionService,
        },
        stats::{PostgresGameHistoryRepository, PostgresStatsRepository, StatsService},
        user::mapping_service::InMemoryPlayerMappingService,
        websockets::InMemoryConnectionManager,
    };
    use sqlx::PgPool;
    use std::time::Duration;

    /// A fresh server process sharing the same database.
    fn boot(pool: &PgPool) -> AppState {
        let sessions = Arc::new(PostgresSessionRepository::new(pool.clone()));
        let names = Arc::new(InMemoryPlayerMappingService::new());
        let rooms = Arc::new(PostgresRoomRepository::new(pool.clone()));
        let bots = Arc::new(BotManager::with_repository(Arc::new(
            PostgresBotRepository::new(pool.clone()),
        )));
        let stats = StatsService::builder(Arc::new(PostgresStatsRepository::new(pool.clone())))
            .with_bot_manager(bots.clone())
            .with_game_history_repository(Arc::new(PostgresGameHistoryRepository::new(
                pool.clone(),
            )))
            .build();
        AppState::builder()
            .with_session_service(Arc::new(SessionService::new(sessions, names.clone())))
            .with_room_service(Arc::new(RoomService::new(rooms.clone())))
            .with_connection_manager(Arc::new(InMemoryConnectionManager::new()))
            .with_game_service(Arc::new(GameService::with_repository(
                Arc::new(PostgresGameRepository::new(pool.clone())),
                names.clone(),
            )))
            .with_player_mapping(names)
            .with_bot_manager(bots)
            .with_stats_service(Arc::new(stats))
            .with_activity_subscriber(Arc::new(ActivityRoomSubscriber::new(Arc::new(
                ActivityTracker::new(rooms),
            ))))
            .build()
            .unwrap()
    }

    /// One human and three easy bots seated in an active room.
    async fn seat_room(state: &AppState, pool: &PgPool) -> (String, String) {
        let mut session = SessionModel::new("alice".to_string(), 1);
        session.avatar = Some("teapot".to_string());
        PostgresSessionRepository::new(pool.clone())
            .create_session(&session)
            .await
            .unwrap();
        let room = state
            .room_service
            .create_room(RoomCreateRequest {
                host_uuid: session.id.clone(),
            })
            .await
            .unwrap();
        assert!(state.ensure_room_active(&room.id).await.unwrap());
        for _ in 0..3 {
            let bot = state
                .bot_manager
                .create_bot(room.id.clone(), BotDifficulty::Easy)
                .await
                .unwrap();
            state
                .player_mapping
                .register_player(bot.uuid.clone(), bot.name.clone())
                .await
                .unwrap();
            state
                .room_service
                .join_room(room.id.clone(), bot.uuid)
                .await
                .unwrap();
        }
        (room.id, session.id)
    }

    async fn start_game(state: &AppState, room_id: &str) {
        let room = state.room_service.get_room(room_id).await.unwrap().unwrap();
        state
            .game_service
            .create_game(room_id, &room.player_uuids)
            .await
            .unwrap();
    }

    /// Play for whoever is to act, using the basic bot strategy, until `stop` says so.
    async fn play_until(
        state: &AppState,
        room_id: &str,
        stop: impl Fn(&crate::game::Game) -> bool,
    ) {
        let strategy = crate::bot::basic_strategy::BasicBotStrategy::new();
        for _ in 0..500 {
            let game = state.game_service.get_game(room_id).await.unwrap();
            if stop(&game) {
                return;
            }
            let player = game.current_player_turn();
            let cards: Vec<Card> = strategy
                .decide_move(&game, &player)
                .await
                .unwrap_or_default();
            state
                .game_service
                .try_play_move(room_id, &player, &cards)
                .await
                .unwrap();
        }
        panic!("game never reached the wanted state");
    }

    /// Poll the saved game until `check` accepts it.
    async fn wait_for_game(
        state: &AppState,
        room_id: &str,
        check: impl Fn(Option<crate::game::Game>) -> bool,
    ) {
        for _ in 0..100 {
            if check(state.game_service.get_game(room_id).await) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("condition not met within 5 seconds");
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn restores_bots_and_names_once(pool: PgPool) {
        let old = boot(&pool);
        let (room_id, human) = seat_room(&old, &pool).await;
        // Stopped after creating a bot but before seating it.
        sqlx::query("INSERT INTO active_room_bots VALUES ('bot-stray', $1, 'Stray', 'easy')")
            .bind(&room_id)
            .execute(&pool)
            .await
            .unwrap();

        let new = boot(&pool);
        let (a, b) = tokio::join!(
            new.ensure_room_active(&room_id),
            new.ensure_room_active(&room_id)
        );
        assert!(a.unwrap() && b.unwrap());

        assert_eq!(new.event_bus.listener_count(&room_id).await, 5);
        assert_eq!(new.bot_manager.get_bots_in_room(&room_id).await.len(), 3);
        let room = new.room_service.get_room(&room_id).await.unwrap().unwrap();
        for uuid in room.get_player_uuids() {
            assert!(new.player_mapping.get_playername(uuid).await.is_some());
        }
        assert_eq!(
            new.player_mapping.get_playername(&human).await.as_deref(),
            Some("alice")
        );
        assert_eq!(
            new.player_mapping.get_avatar(&human).await.as_deref(),
            Some("teapot")
        );
        assert!(!new.ensure_room_active("no-such-room").await.unwrap());
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn bot_takes_its_turn_after_restart(pool: PgPool) {
        let old = boot(&pool);
        let (room_id, human) = seat_room(&old, &pool).await;
        start_game(&old, &room_id).await;
        play_until(&old, &room_id, |g| {
            !g.move_log().is_empty() && g.current_player_turn() != human
        })
        .await;

        let new = boot(&pool);
        new.ensure_room_active(&room_id).await.unwrap();
        let before = new.game_service.get_game(&room_id).await.unwrap();
        new.resume_restored_game(&room_id).await;
        wait_for_game(&new, &room_id, |game| {
            game.is_none_or(|g| g.move_log().len() > before.move_log().len())
        })
        .await;
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn unfinished_win_counts_once_and_scores_survive(pool: PgPool) {
        let old = boot(&pool);
        let (room_id, _) = seat_room(&old, &pool).await;
        start_game(&old, &room_id).await;
        play_until(&old, &room_id, |g| g.is_finished()).await;
        // Recorded, but stopped before the finished game was removed.
        let game = old.game_service.get_game(&room_id).await.unwrap();
        let winner = game.players().iter().find(|p| p.cards.is_empty()).unwrap();
        let (_, before) = old
            .stats_service
            .process_completed_game(&room_id, &game, &winner.uuid)
            .await
            .unwrap();
        assert_eq!(before.games_played, 1);

        let new = boot(&pool);
        new.ensure_room_active(&room_id).await.unwrap();
        new.resume_restored_game(&room_id).await;
        wait_for_game(&new, &room_id, |game| game.is_none()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let after = new.stats_service.get_room_stats(&room_id).await.unwrap();
        assert_eq!(
            serde_json::to_value(after.unwrap()).unwrap(),
            serde_json::to_value(before).unwrap()
        );
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn unreadable_game_returns_room_to_lobby(pool: PgPool) {
        let old = boot(&pool);
        let (room_id, _) = seat_room(&old, &pool).await;
        start_game(&old, &room_id).await;
        sqlx::query("UPDATE active_games SET game_state = '{\"old\": true}'")
            .execute(&pool)
            .await
            .unwrap();

        let new = boot(&pool);
        assert!(new.ensure_room_active(&room_id).await.unwrap());
        let games: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM active_games")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(games, 0);
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn only_old_games_without_a_room_are_orphans(pool: PgPool) {
        let state = boot(&pool);
        let (room_id, _) = seat_room(&state, &pool).await;
        start_game(&state, &room_id).await;
        sqlx::query(
            "INSERT INTO active_games (room_id, game_state, created_at, updated_at) VALUES \
             ('gone-old', '{}', NOW(), NOW() - INTERVAL '25 hours'), \
             ('gone-new', '{}', NOW(), NOW())",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE active_games SET updated_at = NOW() - INTERVAL '25 hours' WHERE room_id = $1",
        )
        .bind(&room_id)
        .execute(&pool)
        .await
        .unwrap();

        let day = Duration::from_secs(24 * 60 * 60);
        let removed = state.game_service.remove_orphaned_games(day).await.unwrap();
        assert_eq!(removed, 1);
        let left: Vec<String> =
            sqlx::query_scalar("SELECT room_id FROM active_games WHERE room_id <> 'gone-new'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(left, [room_id]);
    }
}
