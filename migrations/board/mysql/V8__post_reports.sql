-- Who reported which post, once per member. resolved_at NULL means no
-- administrator has dealt with the report yet.
CREATE TABLE post_reports (
    post_id     VARCHAR(36)  NOT NULL,
    reporter_id VARCHAR(36)  NOT NULL,
    reason      VARCHAR(20)  NOT NULL,
    created_at  TIMESTAMP(6) NOT NULL,
    resolved_at TIMESTAMP(6) NULL,
    PRIMARY KEY (post_id, reporter_id),
    CONSTRAINT fk_post_reports_post FOREIGN KEY (post_id) REFERENCES posts (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_post_reports_reporter ON post_reports (reporter_id);
CREATE INDEX idx_post_reports_resolved ON post_reports (resolved_at, post_id);
