-- News of a folder that has not got through yet, so neither a restart nor a crash loses it (wasl#142).
-- theirs = 0: the folder changed here and the device has not been told. The row goes in with the change
-- itself. '' stands for every device the folder is shared with, until wasl-devices, which knows the
-- group, writes one row for each.
-- theirs = 1: the device said that the folder changed there, and that has not been read yet.
-- n counts, so what comes up while a device is being told, or read, stays.
CREATE TABLE device_news (
    pair_id   TEXT NOT NULL REFERENCES pairs(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    theirs    INTEGER NOT NULL,
    n         INTEGER NOT NULL,
    PRIMARY KEY (pair_id, device_id, theirs)
);
