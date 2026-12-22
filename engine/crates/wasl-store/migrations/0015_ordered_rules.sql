-- A pair's ordered ignore rules, one per line: the first that matches decides, and `!` keeps
-- (`wasl_ignore::ordered`). Filled when a folder is taken over from Syncthing. NULL has none.
ALTER TABLE pairs ADD COLUMN ordered_rules TEXT;
