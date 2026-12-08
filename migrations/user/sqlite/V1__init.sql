-- user service schema (SQLite, local development and tests). Timestamps are RFC 3339 text. Applied by the Flyway CLI.
CREATE TABLE users (
    id            TEXT  PRIMARY KEY,
    -- NULL after withdrawal (personal data erased) or for OAuth-only accounts.
    -- NULLs do not collide in a UNIQUE index, so a withdrawn email is free again.
    email         TEXT UNIQUE,
    password_hash TEXT,
    nickname      TEXT  NOT NULL,
    created_at    TEXT  NOT NULL,
    updated_at    TEXT  NOT NULL,
    deleted_at    TEXT
);
CREATE INDEX idx_users_deleted_at ON users (deleted_at);

CREATE TABLE user_identities (
    provider     TEXT  NOT NULL,
    provider_uid TEXT NOT NULL,
    user_id      TEXT  NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at   TEXT  NOT NULL,
    PRIMARY KEY (provider, provider_uid)
);
CREATE INDEX idx_user_identities_user ON user_identities (user_id);

CREATE TABLE notifications (
    id         TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,
    payload    TEXT        NOT NULL,
    created_at TEXT NOT NULL,
    read_at    TEXT
);
CREATE INDEX idx_notifications_user_created ON notifications (user_id, created_at);
