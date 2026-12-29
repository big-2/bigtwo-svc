use async_trait::async_trait;
use sqlx::{PgPool, Row};

use super::types::BotPlayer;
use crate::shared::AppError;

/// Durable storage for bots, so they can be restored with their room.
#[async_trait]
pub trait BotRepository: Send + Sync {
    async fn save_bot(&self, bot: &BotPlayer) -> Result<(), AppError>;
    async fn delete_bot(&self, bot_uuid: &str) -> Result<(), AppError>;
    async fn delete_bots_in_room(&self, room_id: &str) -> Result<(), AppError>;
    async fn load_bots_in_room(&self, room_id: &str) -> Result<Vec<BotPlayer>, AppError>;
}

pub struct PostgresBotRepository {
    pool: PgPool,
}

impl PostgresBotRepository {
    #[allow(dead_code)] // Used by the binary target when PostgreSQL is configured.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(error: impl std::fmt::Display) -> AppError {
    AppError::DatabaseError(error.to_string())
}

#[async_trait]
impl BotRepository for PostgresBotRepository {
    async fn save_bot(&self, bot: &BotPlayer) -> Result<(), AppError> {
        let difficulty = serde_json::to_value(bot.difficulty).map_err(db_error)?;
        sqlx::query(
            "INSERT INTO active_room_bots (bot_uuid, room_id, name, difficulty) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&bot.uuid)
        .bind(&bot.room_id)
        .bind(&bot.name)
        .bind(difficulty.as_str())
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(())
    }

    async fn delete_bot(&self, bot_uuid: &str) -> Result<(), AppError> {
        sqlx::query("DELETE FROM active_room_bots WHERE bot_uuid = $1")
            .bind(bot_uuid)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(())
    }

    async fn delete_bots_in_room(&self, room_id: &str) -> Result<(), AppError> {
        sqlx::query("DELETE FROM active_room_bots WHERE room_id = $1")
            .bind(room_id)
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        Ok(())
    }

    async fn load_bots_in_room(&self, room_id: &str) -> Result<Vec<BotPlayer>, AppError> {
        let rows = sqlx::query(
            "SELECT bot_uuid, room_id, name, difficulty FROM active_room_bots WHERE room_id = $1",
        )
        .bind(room_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;

        rows.into_iter()
            .map(|row| {
                let difficulty: String = row.get("difficulty");
                Ok(BotPlayer {
                    uuid: row.get("bot_uuid"),
                    name: row.get("name"),
                    room_id: row.get("room_id"),
                    difficulty: serde_json::from_value(difficulty.into()).map_err(db_error)?,
                })
            })
            .collect()
    }
}
