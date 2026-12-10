-- Uploaded files. The bytes live in object storage; a row is pending until
-- the upload callback checks the stored object.
CREATE TABLE files (
    id          VARCHAR(36)  PRIMARY KEY,
    owner_id    VARCHAR(36)  NOT NULL,
    storage_key VARCHAR(512) NOT NULL,
    storage     VARCHAR(20)  NOT NULL,
    file_name   VARCHAR(255) NOT NULL,
    mime_type   VARCHAR(100) NOT NULL,
    size        BIGINT       NOT NULL,
    status      VARCHAR(20)  NOT NULL,
    created_at  TIMESTAMPTZ  NOT NULL,
    updated_at  TIMESTAMPTZ  NOT NULL,
    deleted_at  TIMESTAMPTZ
);
CREATE INDEX idx_files_status_created ON files (status, created_at);
