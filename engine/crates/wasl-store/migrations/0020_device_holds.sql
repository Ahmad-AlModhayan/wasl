-- A deletion a person said yes to when Wasl stopped to ask: the other devices don't ask again.
ALTER TABLE device_index ADD COLUMN asked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX device_index_asked ON device_index (pair_id, seq) WHERE asked = 1;

-- What the mass-delete guard holds between devices, as JSON (`DeviceHolds`).
CREATE TABLE device_holds (
    pair_id TEXT PRIMARY KEY REFERENCES pairs (id) ON DELETE CASCADE,
    state   TEXT NOT NULL
);
