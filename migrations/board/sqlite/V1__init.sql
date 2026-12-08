-- board service schema (SQLite, local development and tests). Timestamps are RFC 3339 text. Applied by the Flyway CLI.
CREATE TABLE posts (
    id         TEXT  PRIMARY KEY,
    author_id  TEXT  NOT NULL,
    title      TEXT NOT NULL,
    content    TEXT         NOT NULL,
    created_at TEXT  NOT NULL,
    updated_at TEXT  NOT NULL,
    deleted_at TEXT
);
CREATE INDEX idx_posts_created_at ON posts (created_at);
CREATE INDEX idx_posts_author ON posts (author_id);

CREATE TABLE comments (
    id         TEXT   PRIMARY KEY,
    post_id    TEXT   NOT NULL REFERENCES posts (id),
    author_id  TEXT   NOT NULL,
    body       TEXT NOT NULL,
    created_at TEXT   NOT NULL,
    deleted_at TEXT
);
CREATE INDEX idx_comments_post_created ON comments (post_id, created_at);

-- Transactional outbox: written in the same transaction as the change,
-- published to Redis Streams by a relay.
CREATE TABLE outbox_events (
    id           TEXT  PRIMARY KEY,
    event_type   TEXT NOT NULL,
    body         TEXT         NOT NULL,
    created_at   TEXT  NOT NULL,
    published_at TEXT
);
CREATE INDEX idx_outbox_pending ON outbox_events (published_at, created_at);
