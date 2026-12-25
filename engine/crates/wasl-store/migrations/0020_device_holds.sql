-- A deletion a person said yes to when Wasl stopped to ask: the other devices don't ask again.
ALTER TABLE device_index ADD COLUMN asked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX device_index_asked ON device_index (pair_id, seq) WHERE asked = 1;

-- What the mass-delete guard holds between devices, as JSON (`DeviceHolds`).
CREATE TABLE device_holds (
    pair_id TEXT PRIMARY KEY REFERENCES pairs (id) ON DELETE CASCADE,
    state   TEXT NOT NULL
);

-- The names behind every stop, by device ('' for what is gone from here, 'drive' for Drive's own stop).
-- what: 0 the person is asked about it; 1 it arrived with a content that was here, so it may be where a
-- deleted file went; 2 the person answered; 3 it was restored, and is to be newer than any deletion;
-- 4 it is held, or could not be looked at since the person was asked; 5 the person wants it back.
CREATE TABLE device_held (
    pair_id TEXT NOT NULL REFERENCES pairs (id) ON DELETE CASCADE,
    peer    TEXT NOT NULL,
    key     TEXT NOT NULL,
    what    INTEGER NOT NULL,
    PRIMARY KEY (pair_id, peer, what, key)
) WITHOUT ROWID;

-- Which stop it is: an answer names the one the person saw. NULL for one from before.
ALTER TABLE blocked_plans ADD COLUMN stop_id TEXT;
