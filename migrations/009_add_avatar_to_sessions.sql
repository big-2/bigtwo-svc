-- Avatar design the player picked. NULL means they have not picked one,
-- in which case clients show a default derived from the player id.
ALTER TABLE user_sessions
ADD COLUMN avatar VARCHAR(32);
