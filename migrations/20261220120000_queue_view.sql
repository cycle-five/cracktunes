-- The form a guild's new queue messages start in: 'full' or 'collapsed'. NULL
-- means the guild has not chosen, and the bot's default (QUEUE_VIEW) applies.
-- A nullable column with no default, so a release that does not know it can
-- keep reading and writing guild_settings while this one is applied.
ALTER TABLE guild_settings
    ADD COLUMN IF NOT EXISTS queue_view TEXT NULL;
