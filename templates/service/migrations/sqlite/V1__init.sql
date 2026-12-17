-- tmplsvc service schema (SQLite, local development and tests). Timestamps are RFC 3339 text.
CREATE TABLE items (
    id         TEXT NOT NULL PRIMARY KEY,
    owner_id   TEXT NOT NULL,
    name       TEXT NOT NULL,
    created_at TEXT NOT NULL,
    deleted_at TEXT
);
CREATE INDEX idx_items_created_at ON items (created_at);
-- The public list: active items in either sort order, paged by the index.
CREATE INDEX idx_items_active_created ON items (deleted_at, created_at, id);
CREATE INDEX idx_items_active_name ON items (deleted_at, name, id);

-- Transactional outbox: written in the same transaction as the change,
-- published to the broker by a relay.
CREATE TABLE outbox_events (
    id           TEXT  PRIMARY KEY,
    event_type   TEXT NOT NULL,
    body         TEXT         NOT NULL,
    created_at   TEXT  NOT NULL,
    published_at TEXT
);
CREATE INDEX idx_outbox_pending ON outbox_events (published_at, created_at);

-- What administrators changed. Rows are written in the transaction of the
-- change and are never updated or deleted; detail is a JSON object without
-- emails or nicknames, because a row outlives the member it is about.
CREATE TABLE admin_audit_log (
    id          TEXT NOT NULL PRIMARY KEY,
    actor_id    TEXT NOT NULL,
    action      TEXT NOT NULL,
    target_type TEXT NOT NULL,
    target_id   TEXT NOT NULL,
    detail      TEXT NOT NULL,
    created_at  TEXT NOT NULL
);
CREATE INDEX idx_admin_audit_log_created_at ON admin_audit_log (created_at, id);
CREATE INDEX idx_admin_audit_log_target ON admin_audit_log (target_type, target_id, created_at);

CREATE TRIGGER admin_audit_log_no_update BEFORE UPDATE ON admin_audit_log
BEGIN
    SELECT RAISE(ABORT, 'admin_audit_log rows are never changed');
END;
CREATE TRIGGER admin_audit_log_no_delete BEFORE DELETE ON admin_audit_log
BEGIN
    SELECT RAISE(ABORT, 'admin_audit_log rows are never changed');
END;

-- The audit log filtered by target alone, newest first.
CREATE INDEX idx_admin_audit_log_target_id ON admin_audit_log (target_id, created_at, id);
