-- Who reported which post, once per member. resolved_at NULL means no
-- administrator has dealt with the report yet.
CREATE TABLE post_reports (
    post_id     VARCHAR(36) NOT NULL REFERENCES posts (id),
    reporter_id VARCHAR(36) NOT NULL,
    reason      VARCHAR(20) NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL,
    resolved_at TIMESTAMPTZ,
    PRIMARY KEY (post_id, reporter_id)
);
CREATE INDEX idx_post_reports_reporter ON post_reports (reporter_id);
CREATE INDEX idx_post_reports_resolved ON post_reports (resolved_at, post_id);
