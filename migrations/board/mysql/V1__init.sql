-- board service schema (MySQL 8). TIMESTAMP holds UTC; its range ends in 2038 (known limitation). Applied by the Flyway CLI.
CREATE TABLE posts (
    id         VARCHAR(36)  PRIMARY KEY,
    author_id  VARCHAR(36)  NOT NULL,
    title      VARCHAR(200) NOT NULL,
    content    TEXT         NOT NULL,
    created_at TIMESTAMP(6)  NOT NULL,
    updated_at TIMESTAMP(6)  NOT NULL,
    deleted_at TIMESTAMP(6) NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_posts_created_at ON posts (created_at);
CREATE INDEX idx_posts_author ON posts (author_id);

CREATE TABLE comments (
    id         VARCHAR(36)   PRIMARY KEY,
    post_id    VARCHAR(36)   NOT NULL REFERENCES posts (id),
    author_id  VARCHAR(36)   NOT NULL,
    body       VARCHAR(2000) NOT NULL,
    created_at TIMESTAMP(6)   NOT NULL,
    deleted_at TIMESTAMP(6) NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_comments_post_created ON comments (post_id, created_at);

-- Transactional outbox: written in the same transaction as the change,
-- published to Redis Streams by a relay.
CREATE TABLE outbox_events (
    id           VARCHAR(36)  PRIMARY KEY,
    event_type   VARCHAR(100) NOT NULL,
    body         TEXT         NOT NULL,
    created_at   TIMESTAMP(6)  NOT NULL,
    published_at TIMESTAMP(6) NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_outbox_pending ON outbox_events (published_at, created_at);
