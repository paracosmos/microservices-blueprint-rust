-- board service schema (PostgreSQL). Applied by the Flyway CLI.
CREATE TABLE posts (
    id         VARCHAR(36)  PRIMARY KEY,
    author_id  VARCHAR(36)  NOT NULL,
    title      VARCHAR(200) NOT NULL,
    content    TEXT         NOT NULL,
    created_at TIMESTAMPTZ  NOT NULL,
    updated_at TIMESTAMPTZ  NOT NULL,
    deleted_at TIMESTAMPTZ
);
CREATE INDEX idx_posts_created_at ON posts (created_at);
CREATE INDEX idx_posts_author ON posts (author_id);

CREATE TABLE comments (
    id         VARCHAR(36)   PRIMARY KEY,
    post_id    VARCHAR(36)   NOT NULL REFERENCES posts (id),
    author_id  VARCHAR(36)   NOT NULL,
    body       VARCHAR(2000) NOT NULL,
    created_at TIMESTAMPTZ   NOT NULL,
    deleted_at TIMESTAMPTZ
);
CREATE INDEX idx_comments_post_created ON comments (post_id, created_at);

-- Transactional outbox: written in the same transaction as the change,
-- published to Redis Streams by a relay.
CREATE TABLE outbox_events (
    id           VARCHAR(36)  PRIMARY KEY,
    event_type   VARCHAR(100) NOT NULL,
    body         TEXT         NOT NULL,
    created_at   TIMESTAMPTZ  NOT NULL,
    published_at TIMESTAMPTZ
);
CREATE INDEX idx_outbox_pending ON outbox_events (published_at, created_at);
