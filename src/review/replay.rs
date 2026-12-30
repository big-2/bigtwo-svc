use serde::Serialize;
use thiserror::Error;

use crate::{
    bot::ai_strategy::{AiBotStrategy, PredictRequest},
    game::Game,
    stats::CompletedGameDetailResponse,
};

/// One of the player's turns and what they did with it.
#[derive(Debug, Serialize)]
pub struct ReviewPosition {
    sequence: u32,
    move_made: Vec<String>, // empty for a pass
    /// What the player could not see, in turn order after them. Only for playing a line on
    /// with the real cards, never for judging the move.
    #[serde(skip_serializing_if = "Option::is_none")]
    opponent_hands: Option<Vec<Vec<String>>>,
    #[serde(flatten)]
    seen: PredictRequest,
}

impl ReviewPosition {
    pub fn sequence(&self) -> u32 {
        self.sequence
    }

    /// The turn exactly as the player saw it.
    pub fn without_hidden_cards(self) -> Self {
        Self {
            opponent_hands: None,
            ..self
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReplayError {
    #[error("starting hands were not stored for this game")]
    MissingHands,
    #[error("the stored moves do not replay: {0}")]
    Inconsistent(String),
}

/// Everyone at the table in turn order, starting with `player_uuid`.
pub fn seats_from(detail: &CompletedGameDetailResponse, player_uuid: &str) -> Vec<String> {
    // Everyone acts once before anyone acts twice, so the opening moves give the seating order.
    let mut seats: Vec<String> = detail
        .moves
        .iter()
        .take(detail.players.len())
        .map(|mv| mv.player_uuid.clone())
        .collect();
    let first = seats.iter().position(|uuid| uuid == player_uuid);
    seats.rotate_left(first.unwrap_or(0));
    seats
}

/// Replays a finished game and returns every turn `player_uuid` took.
pub fn player_turns(
    detail: &CompletedGameDetailResponse,
    player_uuid: &str,
) -> Result<Vec<ReviewPosition>, ReplayError> {
    let order = seats_from(detail, player_uuid);
    let mut seats = Vec::with_capacity(order.len());
    for uuid in &order {
        let hand = detail
            .players
            .iter()
            .find(|player| player.player_uuid == *uuid)
            .and_then(|player| player.starting_hand.clone())
            .filter(|hand| !hand.is_empty())
            .ok_or(ReplayError::MissingHands)?;
        seats.push((uuid.clone(), uuid.clone(), hand));
    }

    let inconsistent = |e: &dyn std::fmt::Display| ReplayError::Inconsistent(e.to_string());
    let mut game =
        Game::new_game_with_cards(detail.game_id.clone(), seats).map_err(|e| inconsistent(&e))?;
    let bot = AiBotStrategy::new();
    let mut turns = Vec::new();

    for mv in &detail.moves {
        if mv.player_uuid == player_uuid {
            let seen = bot
                .request_for_turn(&game, player_uuid)
                .ok_or_else(|| inconsistent(&"not a four-player turn"))?;
            // It is the player's turn, so everyone after them in turn order is an opponent.
            let opponent_hands = game
                .players()
                .iter()
                .cycle()
                .skip_while(|player| player.uuid != player_uuid)
                .skip(1)
                .take(game.players().len() - 1)
                .map(|player| player.cards.iter().map(|card| card.to_string()).collect())
                .collect();
            turns.push(ReviewPosition {
                sequence: mv.sequence,
                move_made: mv.cards.iter().map(|card| card.to_string()).collect(),
                opponent_hands: Some(opponent_hands),
                seen,
            });
        }
        game.play_cards(&mv.player_uuid, &mv.cards)
            .map_err(|e| inconsistent(&e))?;
    }

    Ok(turns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        game::Card,
        stats::{InMemoryGameHistoryRepository, InMemoryStatsRepository, StatsService},
    };
    use std::sync::Arc;

    fn cards(text: &str) -> Vec<Card> {
        text.split_whitespace()
            .map(|card| Card::from_string(card).unwrap())
            .collect()
    }

    /// Plays a short game through the stats service and reads it back the way the API does.
    async fn finished_game() -> CompletedGameDetailResponse {
        let seats = [
            ("zoe", "3D 9C KS"),
            ("bob", "4D TC AH"),
            ("amy", "5D 5H 2S"),
            ("dan", "6D JC QH"),
        ]
        .map(|(id, hand)| (id.to_string(), id.to_string(), cards(hand)));
        let mut game = Game::new_game_with_cards("room".to_string(), seats.to_vec()).unwrap();
        for (player, played) in [
            ("zoe", "3D"),
            ("bob", "4D"),
            ("amy", "2S"),
            ("dan", ""),
            ("zoe", ""),
            ("bob", ""),
            ("amy", "5D 5H"),
        ] {
            game.play_cards(player, &cards(played)).unwrap();
        }

        let service = StatsService::builder(Arc::new(InMemoryStatsRepository::new()))
            .with_game_history_repository(Arc::new(InMemoryGameHistoryRepository::new()))
            .build();
        let (result, _) = service
            .process_completed_game("room", &game, "amy")
            .await
            .unwrap();
        service
            .get_completed_game_for_player("amy", &result.game_id)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn replays_each_turn_as_the_player_saw_it() {
        let turns = player_turns(&finished_game().await, "amy").unwrap();
        let turns = serde_json::to_value(turns).unwrap();

        assert_eq!(turns.as_array().unwrap().len(), 2);
        assert_eq!(turns[0]["sequence"], 3);
        assert_eq!(turns[0]["move_made"], serde_json::json!(["2S"]));
        assert_eq!(
            turns[0]["hand_cards"],
            serde_json::json!(["5D", "5H", "2S"])
        );
        assert_eq!(turns[0]["last_non_pass_cards"], serde_json::json!(["4D"]));
        assert_eq!(
            turns[0]["player_card_counts"],
            serde_json::json!([2, 2, 3, 3])
        );
        assert_eq!(turns[0]["current_player_index"], 2);
        assert_eq!(
            turns[0]["opponent_hands"],
            serde_json::json!([["6D", "JC", "QH"], ["9C", "KS"], ["TC", "AH"]])
        );
        assert_eq!(turns[0]["allow_pass"], true);

        assert_eq!(turns[1]["sequence"], 7);
        assert_eq!(turns[1]["hand_cards"], serde_json::json!(["5D", "5H"]));
        assert_eq!(turns[1]["allow_pass"], false);
    }

    #[tokio::test]
    async fn turns_to_judge_hold_no_hidden_cards() {
        let turns: Vec<_> = player_turns(&finished_game().await, "amy")
            .unwrap()
            .into_iter()
            .map(ReviewPosition::without_hidden_cards)
            .collect();
        let sent = serde_json::to_string(&turns).unwrap();
        for hidden in ["9C", "KS", "TC", "AH", "6D", "JC", "QH"] {
            assert!(
                !sent.contains(hidden),
                "{hidden} was sent to the bot service"
            );
        }
    }

    #[tokio::test]
    async fn seats_start_with_the_player() {
        let detail = finished_game().await;
        assert_eq!(seats_from(&detail, "amy"), ["amy", "dan", "zoe", "bob"]);
        assert_eq!(seats_from(&detail, "zoe"), ["zoe", "bob", "amy", "dan"]);
    }

    #[tokio::test]
    async fn starting_hands_stay_out_of_the_match_detail_response() {
        let sent = serde_json::to_string(&finished_game().await).unwrap();
        assert!(!sent.contains("starting_hand"));
    }

    #[tokio::test]
    async fn games_without_starting_hands_cannot_be_replayed() {
        let mut detail = finished_game().await;
        detail.players[0].starting_hand = None;
        assert_eq!(
            player_turns(&detail, "amy").unwrap_err(),
            ReplayError::MissingHands
        );
    }

    #[tokio::test]
    async fn moves_that_do_not_fit_the_hands_are_reported() {
        let mut detail = finished_game().await;
        detail.moves[1].cards = cards("KS");
        assert!(matches!(
            player_turns(&detail, "amy"),
            Err(ReplayError::Inconsistent(_))
        ));
    }
}
