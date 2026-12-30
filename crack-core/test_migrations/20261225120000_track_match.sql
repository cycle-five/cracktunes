-- The YouTube video each song was matched to, so a playlist played again needs
-- no searches. A song has a row for its Spotify id, when it has one, and one
-- for its title, artist and length. Nothing here says who asked.
CREATE TABLE track_match (
    key TEXT PRIMARY KEY,
    video_id TEXT NOT NULL CHECK (video_id ~ '^[A-Za-z0-9_-]{11}$'),
    title TEXT NOT NULL,
    channel TEXT,
    duration_ms BIGINT,
    -- Which search found it: rusty, ytdlp.
    via TEXT NOT NULL,
    -- How well it fits the song, 0 to 1. NULL: a guess, by its length alone.
    score REAL,
    -- Times the video turned out to be gone. A second one drops the row.
    misses INTEGER NOT NULL DEFAULT 0,
    matched_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- A video that is gone is found by its id.
CREATE INDEX track_match_video_id ON track_match (video_id);
