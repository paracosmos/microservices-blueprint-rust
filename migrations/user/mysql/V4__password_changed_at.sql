-- Time of the last password change; NULL until the first one. Every refresh
-- session of the member ends at a change (OWASP Session Management).
ALTER TABLE users ADD COLUMN password_changed_at TIMESTAMP(6) NULL;
