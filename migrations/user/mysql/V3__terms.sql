-- Terms documents and the consent history (GDPR Art. 7(1): the controller
-- must be able to show that, and to which version, the member consented).
-- Terms rows are written by an operator with SQL (runbook: Terms); a new
-- version is a new row, never an edit of a published one.
CREATE TABLE terms (
    id           VARCHAR(36)  PRIMARY KEY,
    kind         VARCHAR(20)  NOT NULL CHECK (kind IN ('TOS', 'PRIVACY', 'MARKETING')),
    version      VARCHAR(20)  NOT NULL,
    title        VARCHAR(200) NOT NULL,
    content      TEXT         NOT NULL,
    content_url  VARCHAR(500) NULL,
    required     BOOLEAN      NOT NULL,
    effective_at TIMESTAMP(6) NOT NULL,
    created_at   TIMESTAMP(6) NOT NULL,
    UNIQUE (kind, version)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_terms_kind_effective ON terms (kind, effective_at);

-- Append-only: the service inserts rows and never updates them. The current
-- state of a consent is the newest row per (user_id, terms_id).
CREATE TABLE terms_consents (
    id          VARCHAR(36) PRIMARY KEY,
    user_id     VARCHAR(36) NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    terms_id    VARCHAR(36) NOT NULL REFERENCES terms (id),
    action      VARCHAR(10) NOT NULL CHECK (action IN ('agreed', 'withdrawn')),
    occurred_at TIMESTAMP(6) NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_terms_consents_user ON terms_consents (user_id, occurred_at);
