//! Post-game review: replays a finished game and asks the bot service what the Expert
//! would have done on each of the player's turns.

mod handlers;
mod replay;

pub use handlers::{get_game_review, get_my_tendencies, get_turn_review};
