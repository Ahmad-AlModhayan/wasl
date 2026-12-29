-- The files a sync between devices changed (`ADDED`, `CHANGED`, `MOVED`, `REMOVED`).
-- from_device: the name of the device the change came from, NULL when it was made here.
-- moved_from: where a moved file was before.
ALTER TABLE run_events ADD COLUMN from_device TEXT;
ALTER TABLE run_events ADD COLUMN moved_from TEXT;
