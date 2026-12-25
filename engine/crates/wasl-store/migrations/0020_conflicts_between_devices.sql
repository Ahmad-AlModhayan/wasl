-- Conflicts between two devices are kept beside the ones with Drive.
-- other_device: the name of the device the other version came from, NULL when it could be one of several.
-- both_here: both files have been seen in the folder since. Until then one that is missing is on its way.
-- awaited: the version vector of the other version, as JSON: what a deletion elsewhere has to cover to
-- mean that this version won't come.
ALTER TABLE conflicts ADD COLUMN between_devices INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conflicts ADD COLUMN other_device TEXT;
ALTER TABLE conflicts ADD COLUMN both_here INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conflicts ADD COLUMN awaited TEXT;
