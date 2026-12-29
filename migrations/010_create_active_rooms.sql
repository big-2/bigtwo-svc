-- Rooms and their bots, so a restarted server can restore them.
-- The game itself lives in active_games. That table deliberately has no foreign
-- key to active_rooms: servers older than this migration create games without
-- writing a room row.

CREATE TABLE IF NOT EXISTS active_rooms (
    room_id          TEXT PRIMARY KEY,
    host_uuid        TEXT,
    status           TEXT NOT NULL,
    player_uuids     TEXT[] NOT NULL, -- order is seat order
    ready_players    TEXT[] NOT NULL DEFAULT '{}',
    created_at       TIMESTAMPTZ NOT NULL,
    last_activity_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_active_rooms_last_activity
    ON active_rooms (last_activity_at);

CREATE TABLE IF NOT EXISTS active_room_bots (
    bot_uuid   TEXT PRIMARY KEY,
    room_id    TEXT NOT NULL REFERENCES active_rooms(room_id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    difficulty TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_active_room_bots_room
    ON active_room_bots (room_id);
