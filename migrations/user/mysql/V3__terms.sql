-- Terms versions and the consent history (GDPR Art. 7(1)). Operators add
-- terms with SQL; published rows and history rows cannot be updated.
CREATE TABLE terms (
    id           VARCHAR(36)  PRIMARY KEY,
    kind         VARCHAR(20)  NOT NULL CHECK (kind IN ('TOS', 'PRIVACY', 'MARKETING')),
    version      VARCHAR(20)  NOT NULL,
    title        VARCHAR(200) NOT NULL,
    content      MEDIUMTEXT   NOT NULL,
    content_url  VARCHAR(500) NULL,
    required     BOOLEAN      NOT NULL,
    effective_at TIMESTAMP(6) NOT NULL,
    created_at   TIMESTAMP(6) NOT NULL,
    UNIQUE (kind, version),
    UNIQUE (kind, effective_at)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;

-- seq numbers a member's entries 1, 2, 3...; the newest per terms_id is the
-- current answer. Table-level FOREIGN KEY: MySQL ignores column REFERENCES.
CREATE TABLE terms_consents (
    id          VARCHAR(36) PRIMARY KEY,
    user_id     VARCHAR(36) NOT NULL,
    seq         BIGINT      NOT NULL,
    terms_id    VARCHAR(36) NOT NULL,
    action      VARCHAR(10) NOT NULL CHECK (action IN ('agreed', 'withdrawn')),
    occurred_at TIMESTAMP(6) NOT NULL,
    UNIQUE (user_id, seq),
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE,
    FOREIGN KEY (terms_id) REFERENCES terms (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_terms_consents_user_terms ON terms_consents (user_id, terms_id, seq);

CREATE TRIGGER terms_no_update BEFORE UPDATE ON terms FOR EACH ROW
    SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'terms rows are never updated';
CREATE TRIGGER terms_consents_no_update BEFORE UPDATE ON terms_consents FOR EACH ROW
    SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'terms_consents rows are never updated';
