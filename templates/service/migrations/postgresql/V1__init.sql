-- tmplsvc service schema (PostgreSQL). Applied by the Flyway CLI.
CREATE TABLE items (
    id         VARCHAR(36)  PRIMARY KEY,
    owner_id   VARCHAR(36)  NOT NULL,
    name       VARCHAR(100) NOT NULL,
    created_at TIMESTAMPTZ  NOT NULL,
    deleted_at TIMESTAMPTZ
);
CREATE INDEX idx_items_created_at ON items (created_at);
-- The public list: active items in either sort order, paged by the index.
CREATE INDEX idx_items_active_created ON items (deleted_at, created_at, id);
CREATE INDEX idx_items_active_name ON items (deleted_at, name, id);

-- Transactional outbox: written in the same transaction as the change,
-- published to the broker by a relay.
CREATE TABLE outbox_events (
    id           VARCHAR(36)  PRIMARY KEY,
    event_type   VARCHAR(100) NOT NULL,
    body         TEXT         NOT NULL,
    created_at   TIMESTAMPTZ  NOT NULL,
    published_at TIMESTAMPTZ
);
CREATE INDEX idx_outbox_pending ON outbox_events (published_at, created_at);

-- What administrators changed. Rows are written in the transaction of the
-- change and are never updated or deleted; detail is a JSON object without
-- emails or nicknames, because a row outlives the member it is about.
CREATE TABLE admin_audit_log (
    id          VARCHAR(36) PRIMARY KEY,
    actor_id    VARCHAR(36) NOT NULL,
    action      VARCHAR(50) NOT NULL,
    target_type VARCHAR(30) NOT NULL,
    target_id   VARCHAR(36) NOT NULL,
    detail      TEXT        NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL
);
CREATE INDEX idx_admin_audit_log_created_at ON admin_audit_log (created_at, id);
CREATE INDEX idx_admin_audit_log_target ON admin_audit_log (target_type, target_id, created_at);

CREATE FUNCTION reject_audit_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION '% rows are never changed', TG_TABLE_NAME;
END;
$$;
CREATE TRIGGER admin_audit_log_append_only BEFORE UPDATE OR DELETE ON admin_audit_log
    FOR EACH ROW EXECUTE FUNCTION reject_audit_change();

-- The audit log filtered by target alone, newest first.
CREATE INDEX idx_admin_audit_log_target_id ON admin_audit_log (target_id, created_at, id);
