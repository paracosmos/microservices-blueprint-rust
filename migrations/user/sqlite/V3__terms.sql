-- Terms documents and the consent history (GDPR Art. 7(1): the controller
-- must be able to show that, and to which version, the member consented).
-- Terms rows are written by an operator with SQL (runbook: Terms); a new
-- version is a new row, never an edit of a published one.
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
    UNIQUE (kind, version)
);
CREATE INDEX idx_terms_kind_effective ON terms (kind, effective_at);

-- Append-only: the service inserts rows and never updates them. The current
-- state of a consent is the newest row per (user_id, terms_id).
CREATE TABLE terms_consents (
    id          TEXT NOT NULL PRIMARY KEY,
    user_id     TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    terms_id    TEXT NOT NULL REFERENCES terms (id),
    action      TEXT NOT NULL CHECK (action IN ('agreed', 'withdrawn')),
    occurred_at TEXT NOT NULL
);
CREATE INDEX idx_terms_consents_user ON terms_consents (user_id, occurred_at);
