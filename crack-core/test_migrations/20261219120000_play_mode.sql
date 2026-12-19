-- The guild's queue play mode: 'linear' or 'round_robin'. NULL means the
-- guild has not chosen, and the bot's default (QUEUE_PLAY_MODE) applies.
-- A nullable column with no default, so a release that does not know it can
-- keep reading and writing guild_settings while this one is applied.
ALTER TABLE guild_settings
    ADD COLUMN IF NOT EXISTS play_mode TEXT NULL;
