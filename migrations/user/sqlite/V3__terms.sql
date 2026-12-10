-- Terms versions and the consent history (GDPR Art. 7(1)). Operators add
-- terms with SQL; published rows and history rows cannot be updated.
CREATE TABLE terms (
    id           TEXT    PRIMARY KEY,
    kind         TEXT    NOT NULL CHECK (kind IN ('TOS', 'PRIVACY', 'MARKETING')),
    version      TEXT    NOT NULL,
    title        TEXT    NOT NULL,
    content      TEXT    NOT NULL,
    content_url  TEXT,
    required     BOOLEAN NOT NULL,
    effective_at TEXT    NOT NULL,
    created_at   TEXT    NOT NULL,
    UNIQUE (kind, version),
    UNIQUE (kind, effective_at)
);

-- seq numbers a member's entries 1, 2, 3...; the newest per terms_id is the
-- current answer.
CREATE TABLE terms_consents (
    id          TEXT    NOT NULL PRIMARY KEY,
    user_id     TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    terms_id    TEXT    NOT NULL REFERENCES terms (id),
    action      TEXT    NOT NULL CHECK (action IN ('agreed', 'withdrawn')),
    occurred_at TEXT    NOT NULL,
    UNIQUE (user_id, seq)
);
CREATE INDEX idx_terms_consents_user_terms ON terms_consents (user_id, terms_id, seq);

CREATE TRIGGER terms_no_update BEFORE UPDATE ON terms
BEGIN
    SELECT RAISE(ABORT, 'terms rows are never updated');
END;
CREATE TRIGGER terms_consents_no_update BEFORE UPDATE ON terms_consents
BEGIN
    SELECT RAISE(ABORT, 'terms_consents rows are never updated');
END;
