-- The other folders of an old Drive item that is in several: a JSON list, NULL for an item in one
-- (wasl#154). parent_id is the first. Rows from before this know that one only: Drive isn't read again
-- for them. The check before a deletion asks Drive for all of them, and what it finds is written here.
ALTER TABLE drive_nodes ADD COLUMN other_parents_json TEXT;
