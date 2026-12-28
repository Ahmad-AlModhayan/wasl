-- The bin outlives its folder: `trash` no longer goes with the pair (the same table without the
-- reference), and what it takes to put a file back is kept beside it.
CREATE TABLE trash_new (
    id             TEXT PRIMARY KEY NOT NULL,
    pair_id        TEXT NOT NULL,
    side           TEXT NOT NULL,
    key            TEXT NOT NULL,
    reason         TEXT NOT NULL,
    location       TEXT NOT NULL,
    version_no     INTEGER NOT NULL DEFAULT 0,
    deleted_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    size           INTEGER NOT NULL DEFAULT 0,
    account_id     TEXT,
    remote_file_id TEXT,
    display_name   TEXT,
    pair_name      TEXT
);
INSERT INTO trash_new (id, pair_id, side, key, reason, location, version_no, deleted_at, expires_at, size,
                       account_id, remote_file_id, display_name, pair_name)
    SELECT id, pair_id, side, key, reason, location, version_no, deleted_at, expires_at, size,
           account_id, remote_file_id, display_name, pair_name FROM trash;
DROP TABLE trash;
ALTER TABLE trash_new RENAME TO trash;
CREATE INDEX trash_by_expiry ON trash (expires_at);
CREATE INDEX trash_by_pair_key ON trash (pair_id, key);

-- Where the files of a removed folder go back to, and nothing else of it. Gone with the last of them.
CREATE TABLE removed_pairs (
    id           TEXT PRIMARY KEY NOT NULL,
    name         TEXT NOT NULL,
    local_root   TEXT NOT NULL,
    storage_mode TEXT NOT NULL
);
