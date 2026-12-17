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

-- When an administrator hid the post; NULL means it is shown.
ALTER TABLE posts ADD COLUMN hidden_at TIMESTAMPTZ;
