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
-- 4 it is held, or could not be looked at since the person was asked; 5 the person wants it back;
-- 6 a person's choice between two versions took it away.
CREATE TABLE device_held (
    pair_id TEXT NOT NULL REFERENCES pairs (id) ON DELETE CASCADE,
    peer    TEXT NOT NULL,
    key     TEXT NOT NULL,
    what    INTEGER NOT NULL,
    PRIMARY KEY (pair_id, peer, what, key)
) WITHOUT ROWID;

-- Which stop it is: an answer names the one the person saw. NULL for one from before.
ALTER TABLE blocked_plans ADD COLUMN stop_id TEXT;

-- Conflicts between two devices are kept beside the ones with Drive.
-- other_device: the name of the device the other version came from, NULL when it could be one of several.
-- both_here: both files have been seen in the folder since. Until then one that is missing is on its way.
-- awaited: the version vector of the other version, as JSON: what a deletion elsewhere has to cover to
-- mean that this version won't come.
ALTER TABLE conflicts ADD COLUMN between_devices INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conflicts ADD COLUMN other_device TEXT;
ALTER TABLE conflicts ADD COLUMN both_here INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conflicts ADD COLUMN awaited TEXT;
