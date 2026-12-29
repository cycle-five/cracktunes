-- One person's queues. Each save replaces all of the owner's rows. There is no
-- foreign key to "user": the owner is a Discord id and nothing joins on it.
CREATE TABLE person_queue (
    id UUID PRIMARY KEY,
    owner_id BIGINT NOT NULL,
    place INTEGER NOT NULL,          -- 0 is the slot
    name TEXT,
    songs JSONB NOT NULL,            -- Vec<SavedSong>, next to play first
    guild_id BIGINT,                 -- the server it was active in, else NULL
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, place) DEFERRABLE INITIALLY DEFERRED
);
