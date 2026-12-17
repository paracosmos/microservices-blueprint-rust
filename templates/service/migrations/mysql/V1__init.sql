-- tmplsvc service schema (MySQL 8). TIMESTAMP holds UTC; its range ends in 2038 (known limitation). Applied by the Flyway CLI.
CREATE TABLE items (
    id         VARCHAR(36)  PRIMARY KEY,
    owner_id   VARCHAR(36)  NOT NULL,
    name       VARCHAR(100) NOT NULL,
    created_at TIMESTAMP(6) NOT NULL,
    deleted_at TIMESTAMP(6) NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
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
    created_at   TIMESTAMP(6)  NOT NULL,
    published_at TIMESTAMP(6) NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_outbox_pending ON outbox_events (published_at, created_at);

-- What administrators changed. Rows are written in the transaction of the
-- change and are never updated or deleted; detail is a JSON object without
-- emails or nicknames, because a row outlives the member it is about.
CREATE TABLE admin_audit_log (
    id          VARCHAR(36)  PRIMARY KEY,
    actor_id    VARCHAR(36)  NOT NULL,
    action      VARCHAR(50)  NOT NULL,
    target_type VARCHAR(30)  NOT NULL,
    target_id   VARCHAR(36)  NOT NULL,
    detail      TEXT         NOT NULL,
    created_at  TIMESTAMP(6) NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_admin_audit_log_created_at ON admin_audit_log (created_at, id);
CREATE INDEX idx_admin_audit_log_target ON admin_audit_log (target_type, target_id, created_at);

CREATE TRIGGER admin_audit_log_no_update BEFORE UPDATE ON admin_audit_log FOR EACH ROW
    SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'admin_audit_log rows are never changed';
CREATE TRIGGER admin_audit_log_no_delete BEFORE DELETE ON admin_audit_log FOR EACH ROW
    SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'admin_audit_log rows are never changed';

-- The audit log filtered by target alone, newest first.
CREATE INDEX idx_admin_audit_log_target_id ON admin_audit_log (target_id, created_at, id);
