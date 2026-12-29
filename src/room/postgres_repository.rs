use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::PgPool;

use super::{
    models::RoomModel,
    repository::{JoinRoomResult, LeaveRoomResult, RoomRepository},
};
use crate::{bot::types::BotPlayer, shared::AppError};

const SELECT_ROOM: &str = "SELECT room_id AS id, host_uuid, status, player_uuids, ready_players, \
                           created_at, last_activity_at FROM active_rooms";

/// What to do with a locked room row after changing it.
enum RowChange {
    Keep,
    Save,
    Delete,
}

fn db_error(error: sqlx::Error) -> AppError {
    AppError::DatabaseError(error.to_string())
}

/// PostgreSQL room storage, so rooms survive a server restart.
///
/// Who is connected is a fact about this process's sockets, so it stays in memory.
pub struct PostgresRoomRepository {
    pool: PgPool,
    connected: Mutex<HashMap<String, HashSet<String>>>,
}

impl PostgresRoomRepository {
    #[allow(dead_code)] // Used by the binary target when PostgreSQL is configured.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            connected: Mutex::new(HashMap::new()),
        }
    }

    fn set_connected(&self, room_id: &str, player_uuid: &str) {
        self.connected
            .lock()
            .unwrap()
            .entry(room_id.to_string())
            .or_default()
            .insert(player_uuid.to_string());
    }

    fn set_disconnected(&self, room_id: &str, player_uuid: &str) {
        if let Some(players) = self.connected.lock().unwrap().get_mut(room_id) {
            players.remove(player_uuid);
        }
    }

    fn forget_room(&self, room_id: &str) {
        self.connected.lock().unwrap().remove(room_id);
    }

    /// Fill in who is connected. Bots have no socket and always count as connected.
    fn with_connected(&self, mut room: RoomModel) -> RoomModel {
        let connected = self.connected.lock().unwrap();
        let sockets = connected.get(&room.id);
        room.connected_players = room
            .player_uuids
            .iter()
            .filter(|uuid| {
                BotPlayer::is_bot_uuid(uuid) || sockets.is_some_and(|s| s.contains(*uuid))
            })
            .cloned()
            .collect();
        room
    }

    /// Lock a room row, apply `change`, and store the result. `None` if there is no such room.
    async fn change_room<T: Send>(
        &self,
        room_id: &str,
        change: impl FnOnce(&mut RoomModel) -> (RowChange, T) + Send,
    ) -> Result<Option<T>, AppError> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let row =
            sqlx::query_as::<_, RoomModel>(&format!("{SELECT_ROOM} WHERE room_id = $1 FOR UPDATE"))
                .bind(room_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?;
        let Some(mut room) = row else {
            return Ok(None);
        };

        let (row_change, result) = change(&mut room);
        match row_change {
            RowChange::Keep => {}
            RowChange::Save => {
                sqlx::query(
                    "UPDATE active_rooms SET host_uuid = $2, status = $3, player_uuids = $4, \
                     ready_players = $5 WHERE room_id = $1",
                )
                .bind(room_id)
                .bind(&room.host_uuid)
                .bind(&room.status)
                .bind(&room.player_uuids)
                .bind(&room.ready_players)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            }
            RowChange::Delete => {
                sqlx::query("DELETE FROM active_rooms WHERE room_id = $1")
                    .bind(room_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
            }
        }
        tx.commit().await.map_err(db_error)?;
        Ok(Some(result))
    }

    async fn change_ready(
        &self,
        room_id: &str,
        change: impl FnOnce(&mut RoomModel) + Send,
    ) -> Result<(), AppError> {
        self.change_room(room_id, |room| {
            change(room);
            (RowChange::Save, ())
        })
        .await?
        .ok_or_else(|| AppError::NotFound("Room not found".to_string()))
    }
}

#[async_trait]
impl RoomRepository for PostgresRoomRepository {
    async fn create_room(&self, room: &RoomModel) -> Result<(), AppError> {
        let inserted = sqlx::query(
            "INSERT INTO active_rooms (room_id, host_uuid, status, player_uuids, ready_players, \
             created_at, last_activity_at) VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (room_id) DO NOTHING",
        )
        .bind(&room.id)
        .bind(&room.host_uuid)
        .bind(&room.status)
        .bind(&room.player_uuids)
        .bind(&room.ready_players)
        .bind(room.created_at)
        .bind(room.last_activity_at)
        .execute(&self.pool)
        .await
        .map_err(db_error)?
        .rows_affected();

        if inserted == 0 {
            return Err(AppError::Conflict("Room already exists".to_string()));
        }
        for player_uuid in &room.connected_players {
            self.set_connected(&room.id, player_uuid);
        }
        Ok(())
    }

    async fn get_room(&self, room_id: &str) -> Result<Option<RoomModel>, AppError> {
        let room = sqlx::query_as::<_, RoomModel>(&format!("{SELECT_ROOM} WHERE room_id = $1"))
            .bind(room_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(room.map(|room| self.with_connected(room)))
    }

    async fn find_room_for_player(&self, player_uuid: &str) -> Result<Option<RoomModel>, AppError> {
        let room = sqlx::query_as::<_, RoomModel>(&format!(
            "{SELECT_ROOM} WHERE $1 = ANY(player_uuids) ORDER BY last_activity_at DESC LIMIT 1"
        ))
        .bind(player_uuid)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(room.map(|room| self.with_connected(room)))
    }

    async fn list_rooms(&self) -> Result<Vec<RoomModel>, AppError> {
        let rooms = sqlx::query_as::<_, RoomModel>(SELECT_ROOM)
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(rooms
            .into_iter()
            .map(|room| self.with_connected(room))
            .collect())
    }

    async fn try_join_room(
        &self,
        room_id: &str,
        player_uuid: &str,
    ) -> Result<JoinRoomResult, AppError> {
        // `Some((room, newly_joined))`, or `None` when the room is full.
        let joined = self
            .change_room(room_id, |room| {
                if room.has_player(player_uuid) {
                    (RowChange::Keep, Some((room.clone(), false)))
                } else if room.is_full() {
                    (RowChange::Keep, None)
                } else {
                    room.add_player(player_uuid.to_string());
                    (RowChange::Save, Some((room.clone(), true)))
                }
            })
            .await?;

        Ok(match joined {
            None => JoinRoomResult::RoomNotFound,
            Some(None) => JoinRoomResult::RoomFull,
            Some(Some((room, newly_joined))) => {
                if newly_joined {
                    self.set_connected(room_id, player_uuid);
                }
                JoinRoomResult::Success(self.with_connected(room))
            }
        })
    }

    async fn leave_room(
        &self,
        room_id: &str,
        player_uuid: &str,
    ) -> Result<LeaveRoomResult, AppError> {
        let result = self
            .change_room(room_id, |room| {
                if !room.has_player(player_uuid) {
                    (RowChange::Keep, LeaveRoomResult::PlayerNotInRoom)
                } else if room.remove_player_and_reassign_host(player_uuid) {
                    (RowChange::Save, LeaveRoomResult::Success(room.clone()))
                } else {
                    (RowChange::Delete, LeaveRoomResult::RoomDeleted)
                }
            })
            .await?
            .unwrap_or(LeaveRoomResult::RoomNotFound);

        Ok(match result {
            LeaveRoomResult::Success(room) => {
                self.set_disconnected(room_id, player_uuid);
                LeaveRoomResult::Success(self.with_connected(room))
            }
            LeaveRoomResult::RoomDeleted => {
                self.forget_room(room_id);
                LeaveRoomResult::RoomDeleted
            }
            other => other,
        })
    }

    async fn mark_player_disconnected(
        &self,
        room_id: &str,
        player_uuid: &str,
    ) -> Result<(), AppError> {
        self.set_disconnected(room_id, player_uuid);
        Ok(())
    }

    async fn mark_player_connected(
        &self,
        room_id: &str,
        player_uuid: &str,
    ) -> Result<(), AppError> {
        let room = self
            .get_room(room_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Room not found".to_string()))?;
        if room.has_player(player_uuid) {
            self.set_connected(room_id, player_uuid);
        }
        Ok(())
    }

    async fn toggle_ready(&self, room_id: &str, player_uuid: &str) -> Result<(), AppError> {
        self.change_ready(room_id, |room| room.toggle_ready(player_uuid))
            .await
    }

    async fn set_ready(
        &self,
        room_id: &str,
        player_uuid: &str,
        is_ready: bool,
    ) -> Result<(), AppError> {
        self.change_ready(room_id, |room| room.set_ready(player_uuid, is_ready))
            .await
    }

    async fn clear_ready_states(&self, room_id: &str) -> Result<(), AppError> {
        self.change_ready(room_id, |room| room.clear_ready_states())
            .await
    }

    /// Writes at most once a minute per room: expiry is measured in hours.
    async fn update_last_activity(&self, room_id: &str) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE active_rooms SET last_activity_at = NOW() \
             WHERE room_id = $1 AND last_activity_at < NOW() - INTERVAL '1 minute'",
        )
        .bind(room_id)
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(())
    }

    async fn get_inactive_rooms(
        &self,
        inactive_duration: Duration,
    ) -> Result<Vec<String>, AppError> {
        sqlx::query_scalar(
            "SELECT room_id FROM active_rooms \
             WHERE last_activity_at < NOW() - make_interval(secs => $1)",
        )
        .bind(inactive_duration.as_secs_f64())
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)
    }

    async fn delete_room_if_inactive(
        &self,
        room_id: &str,
        inactive_duration: Duration,
    ) -> Result<bool, AppError> {
        let deleted = sqlx::query(
            "DELETE FROM active_rooms \
             WHERE room_id = $1 AND last_activity_at < NOW() - make_interval(secs => $2)",
        )
        .bind(room_id)
        .bind(inactive_duration.as_secs_f64())
        .execute(&self.pool)
        .await
        .map_err(db_error)?
        .rows_affected()
            > 0;
        if deleted {
            self.forget_room(room_id);
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seeded(pool: &PgPool) -> (PostgresRoomRepository, String) {
        let repo = PostgresRoomRepository::new(pool.clone());
        let room = RoomModel::new("host".to_string());
        repo.create_room(&room).await.unwrap();
        (repo, room.id)
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn room_survives_a_new_repository(pool: PgPool) {
        let (repo, id) = seeded(&pool).await;
        repo.try_join_room(&id, "bot-1").await.unwrap();
        repo.try_join_room(&id, "guest").await.unwrap();
        repo.set_ready(&id, "guest", true).await.unwrap();

        let restarted = PostgresRoomRepository::new(pool);
        let room = restarted.get_room(&id).await.unwrap().unwrap();
        assert_eq!(room.player_uuids, ["host", "bot-1", "guest"]);
        assert_eq!(room.ready_players, ["guest"]);
        assert_eq!(room.host_uuid.as_deref(), Some("host"));
        // Humans have to reconnect; bots never disconnect.
        assert_eq!(room.connected_players, ["bot-1"]);
        let found = restarted.find_room_for_player("guest").await.unwrap();
        assert_eq!(found.unwrap().id, id);
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn only_one_player_gets_the_last_seat(pool: PgPool) {
        let (repo, id) = seeded(&pool).await;
        repo.try_join_room(&id, "p2").await.unwrap();
        repo.try_join_room(&id, "p3").await.unwrap();

        let (a, b) = tokio::join!(repo.try_join_room(&id, "p4"), repo.try_join_room(&id, "p5"));
        let full = [a.unwrap(), b.unwrap()]
            .iter()
            .filter(|r| matches!(r, JoinRoomResult::RoomFull))
            .count();
        assert_eq!(full, 1);
        let room = repo.get_room(&id).await.unwrap().unwrap();
        assert_eq!(room.player_uuids.len(), 4);
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn leaving_reassigns_host_then_deletes_bot_only_room(pool: PgPool) {
        let (repo, id) = seeded(&pool).await;
        repo.try_join_room(&id, "bot-1").await.unwrap();
        repo.try_join_room(&id, "guest").await.unwrap();

        match repo.leave_room(&id, "host").await.unwrap() {
            LeaveRoomResult::Success(room) => {
                assert_eq!(room.host_uuid.as_deref(), Some("guest"));
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert!(matches!(
            repo.leave_room(&id, "guest").await.unwrap(),
            LeaveRoomResult::RoomDeleted
        ));
        assert!(repo.get_room(&id).await.unwrap().is_none());
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn duplicate_room_id_is_a_conflict(pool: PgPool) {
        let repo = PostgresRoomRepository::new(pool);
        let room = RoomModel::new("host".to_string());
        repo.create_room(&room).await.unwrap();
        assert!(matches!(
            repo.create_room(&room).await,
            Err(AppError::Conflict(_))
        ));
    }

    #[sqlx::test]
    #[ignore = "requires PostgreSQL"]
    async fn room_active_again_is_not_deleted(pool: PgPool) {
        let day = Duration::from_secs(24 * 60 * 60);
        let (repo, id) = seeded(&pool).await;
        sqlx::query("UPDATE active_rooms SET last_activity_at = NOW() - INTERVAL '25 hours'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            repo.get_inactive_rooms(day).await.unwrap(),
            vec![id.clone()]
        );

        // Activity lands between the scan and the delete.
        repo.update_last_activity(&id).await.unwrap();
        assert!(!repo.delete_room_if_inactive(&id, day).await.unwrap());
        assert!(repo.get_room(&id).await.unwrap().is_some());
    }
}
