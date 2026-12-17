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

-- When an administrator hid the post; NULL means it is shown.
ALTER TABLE posts ADD COLUMN hidden_at TIMESTAMP(6) NULL;
