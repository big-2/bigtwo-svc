//! Post-game review: replays a finished game and asks the bot service which of the
//! player's moves cost them most.

mod handlers;
mod replay;

pub use handlers::get_game_review;
