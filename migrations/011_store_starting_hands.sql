-- Each player's dealt cards, needed to replay a finished game for the post-game review.
-- NULL for games completed before this column existed; those cannot be reviewed.
ALTER TABLE completed_game_players
    ADD COLUMN IF NOT EXISTS starting_hand JSONB;
