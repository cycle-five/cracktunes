-- The servers that turned on Guess the Statistic (`/aa statistic allow:true`), and
-- who did. No row means off, the default: the mode tells a channel whose
-- queue history a fact came from, which nothing else in the bot does.
CREATE TABLE gp_stats_guild (
    guild_id BIGINT PRIMARY KEY,
    allowed_by BIGINT NOT NULL,
    allowed_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
