-- A deletion a person said yes to when Wasl stopped to ask: the other devices don't ask again.
ALTER TABLE device_index ADD COLUMN asked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX device_index_asked ON device_index (pair_id, seq) WHERE asked = 1;

-- What the mass-delete guard holds between devices, as JSON (`DeviceHolds`).
CREATE TABLE device_holds (
    pair_id TEXT PRIMARY KEY REFERENCES pairs (id) ON DELETE CASCADE,
    state   TEXT NOT NULL
);

-- The names behind it, by device ('' for what is gone from here): what the person is asked about, and
-- (came) what arrived with a content that was here, each of which may be where a deleted file went.
CREATE TABLE device_held (
    pair_id TEXT NOT NULL REFERENCES pairs (id) ON DELETE CASCADE,
    peer    TEXT NOT NULL,
    key     TEXT NOT NULL,
    came    INTEGER NOT NULL,
    PRIMARY KEY (pair_id, peer, came, key)
) WITHOUT ROWID;
