-- Uploaded files. The bytes live in object storage; a row is pending until
-- the upload callback checks the stored object.
CREATE TABLE files (
    id          TEXT    PRIMARY KEY,
    owner_id    TEXT    NOT NULL,
    storage_key TEXT    NOT NULL,
    storage     TEXT    NOT NULL,
    file_name   TEXT    NOT NULL,
    mime_type   TEXT    NOT NULL,
    size        INTEGER NOT NULL,
    status      TEXT    NOT NULL,
    created_at  TEXT    NOT NULL,
    updated_at  TEXT    NOT NULL,
    deleted_at  TEXT
);
CREATE INDEX idx_files_status_created ON files (status, created_at);
