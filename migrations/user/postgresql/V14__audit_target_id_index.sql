-- The audit log filtered by target alone, newest first.
CREATE INDEX idx_admin_audit_log_target_id ON admin_audit_log (target_id, created_at, id);
