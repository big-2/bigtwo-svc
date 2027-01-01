//! Games played against bots on a device, without the server.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::game::{Card, Game};

use super::models::CompletedGameDetailResponse;

pub const ROOM_ID: &str = "offline";
/// Every play uses a card and at most three passes follow one, so no game is longer.
const MAX_MOVES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfflineLevel {
    Easy,
    Expert,
}

impl OfflineLevel {
    fn name(self) -> &'static str {
        match self {
            Self::Easy => "easy",
            Self::Expert => "expert",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineGame {
    pub id: String,
    pub level: OfflineLevel,
    /// Seat 0 is the player, the others are bots in turn order.
    pub hands: Vec<Vec<String>>,
    /// In turn order from whoever holds the 3 of diamonds. Empty is a pass.
    pub moves: Vec<Vec<String>>,
    pub finished_at: DateTime<Utc>,
}

/// An offline game that has been checked against the rules.
pub struct ReplayedGame {
    pub game_id: String,
    pub game: Game,
    pub winner_uuid: String,
}

fn stored_id(id: Uuid) -> String {
    format!("{ROOM_ID}-{id}")
}

/// The level is kept in the bot ids, which are stored with every game.
fn bot_id(level: OfflineLevel, seat: usize, id: Uuid) -> String {
    format!("bot-{}-{seat}-{id}", level.name())
}

fn parse_cards(codes: &[String]) -> Option<Vec<Card>> {
    let cards: Vec<Card> = codes
        .iter()
        .map(|code| Card::from_string(code).ok())
        .collect::<Option<_>>()?;
    let mut seen = HashSet::new();
    cards.iter().all(|card| seen.insert(*card)).then_some(cards)
}

impl OfflineGame {
    /// None unless the deal is a full deck and the moves play it out to the end.
    pub fn replay(&self, player_uuid: &str, display_name: &str) -> Option<ReplayedGame> {
        let id = Uuid::parse_str(&self.id).ok()?;
        if self.hands.len() != 4 || self.moves.len() > MAX_MOVES {
            return None;
        }

        let mut deck = HashSet::new();
        let mut seats = Vec::with_capacity(4);
        for (seat, codes) in self.hands.iter().enumerate() {
            let hand = parse_cards(codes).filter(|hand| hand.len() == 13)?;
            deck.extend(hand.iter().copied());
            seats.push(if seat == 0 {
                (display_name.to_string(), player_uuid.to_string(), hand)
            } else {
                (format!("Bot {seat}"), bot_id(self.level, seat, id), hand)
            });
        }
        if deck.len() != 52 {
            return None;
        }

        let game_id = stored_id(id);
        let mut game = Game::new_game_with_cards(game_id.clone(), seats).ok()?;
        let mut winner_uuid = None;
        for (index, codes) in self.moves.iter().enumerate() {
            // Online games cannot reach this: the game screen does not offer a pass to lead.
            if index == 0 && codes.is_empty() {
                return None;
            }
            let player = game.current_player_turn();
            if game.play_cards(&player, &parse_cards(codes)?).ok()? {
                winner_uuid = Some(player);
            }
        }

        Some(ReplayedGame {
            game_id,
            game,
            winner_uuid: winner_uuid?,
        })
    }

    /// The upload a stored game came from, seen by `player_uuid`.
    pub fn from_stored(detail: &CompletedGameDetailResponse, player_uuid: &str) -> Option<Self> {
        let id = detail.game_id.strip_prefix("offline-")?;
        let mut bots: Vec<_> = detail.players.iter().filter(|p| p.is_bot).collect();
        // By seat: the ids differ only there and share the level.
        bots.sort_by(|a, b| a.player_uuid.cmp(&b.player_uuid));
        let level = match bots.first()?.player_uuid.split('-').nth(1)? {
            "easy" => OfflineLevel::Easy,
            "expert" => OfflineLevel::Expert,
            _ => return None,
        };
        let player = detail
            .players
            .iter()
            .find(|p| p.player_uuid == player_uuid)?;
        let codes = |cards: &[Card]| cards.iter().map(Card::to_string).collect::<Vec<_>>();

        Some(Self {
            id: id.to_string(),
            level,
            hands: std::iter::once(player)
                .chain(bots)
                .map(|p| p.starting_hand.as_deref().map(codes))
                .collect::<Option<_>>()?,
            moves: detail.moves.iter().map(|mv| codes(&mv.cards)).collect(),
            finished_at: detail.completed_at,
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A short legal game: seat 0 holds 3 to 6 and wins with five-card hands while the others pass.
    pub fn sample(id: &str) -> OfflineGame {
        let deck: Vec<String> = [
            "3", "4", "5", "6", "7", "8", "9", "T", "J", "Q", "K", "A", "2",
        ]
        .iter()
        .flat_map(|rank| ["D", "C", "H", "S"].map(|suit| format!("{rank}{suit}")))
        .collect();
        let hands: Vec<Vec<String>> = deck.chunks(13).map(<[String]>::to_vec).collect();
        let mine = &hands[0];
        let moves = [
            mine[0..5].to_vec(),
            vec![],
            vec![],
            vec![],
            mine[5..10].to_vec(),
            vec![],
            vec![],
            vec![],
            mine[10..12].to_vec(),
            vec![],
            vec![],
            vec![],
            mine[12..].to_vec(),
        ]
        .to_vec();
        OfflineGame {
            id: id.to_string(),
            level: OfflineLevel::Easy,
            hands,
            moves,
            finished_at: Utc::now(),
        }
    }

    const ID: &str = "6f9619ff-8b86-4d01-b42d-00c04fc964ff";

    fn accepted(change: impl FnOnce(&mut OfflineGame)) -> bool {
        let mut game = sample(ID);
        change(&mut game);
        game.replay("me", "My Name").is_some()
    }

    #[test]
    fn replays_a_full_game() {
        let replayed = sample(ID).replay("me", "My Name").unwrap();
        assert_eq!(replayed.game_id, format!("offline-{ID}"));
        assert_eq!(replayed.winner_uuid, "me");
        let players = replayed.game.players();
        assert_eq!(players[0].name, "My Name");
        assert_eq!(players[2].name, "Bot 2");
        assert_eq!(players[2].uuid, format!("bot-easy-2-{ID}"));
        assert!(crate::bot::types::BotPlayer::is_bot_uuid(&players[2].uuid));
    }

    #[test]
    fn rejects_what_the_rules_do_not_allow() {
        assert!(accepted(|_| {}));
        assert!(!accepted(|g| g.id = "nope".into()));
        assert!(!accepted(|g| g.hands[1][0] = "XX".into()));
        assert!(!accepted(|g| g.hands[1][0] = "é".into()));
        assert!(!accepted(|g| g.hands[1][0] = g.hands[0][0].clone()));
        assert!(!accepted(|g| {
            let card = g.hands[1].pop().unwrap();
            g.hands[0].push(card);
        }));
        assert!(!accepted(|g| {
            g.hands.pop();
        }));
        // Passing to lead the game, one card played twice, someone else's card
        assert!(!accepted(|g| g.moves.insert(0, vec![])));
        assert!(!accepted(|g| g.moves[8] = vec!["5H".into(), "5H".into()]));
        assert!(!accepted(|g| g.moves[0] = vec!["3D".into(), "2S".into()]));
        // Not finished, and moves after the end
        assert!(!accepted(|g| {
            g.moves.pop();
        }));
        assert!(!accepted(|g| g.moves.push(vec![])));
        assert!(!accepted(|g| g.moves = vec![vec![]; MAX_MOVES + 1]));
    }
}
