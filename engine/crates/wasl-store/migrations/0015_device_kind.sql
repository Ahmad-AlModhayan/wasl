-- What each member of the group says it is (`desktop`, `laptop` or `phone`), for its icon. NULL until
-- it has said; a device on an earlier version never does.
ALTER TABLE device_notes ADD COLUMN kind TEXT;
