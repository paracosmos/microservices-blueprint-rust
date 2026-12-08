-- user service schema (MySQL 8). TIMESTAMP holds UTC; its range ends in 2038 (known limitation). Applied by the Flyway CLI.
CREATE TABLE users (
    id            VARCHAR(36)  PRIMARY KEY,
    -- NULL after withdrawal (personal data erased) or for OAuth-only accounts.
    -- NULLs do not collide in a UNIQUE index, so a withdrawn email is free again.
    email         VARCHAR(254) UNIQUE,
    password_hash VARCHAR(255),
    nickname      VARCHAR(50)  NOT NULL,
    created_at    TIMESTAMP(6) NOT NULL,
    updated_at    TIMESTAMP(6) NOT NULL,
    deleted_at    TIMESTAMP(6) NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_users_deleted_at ON users (deleted_at);

CREATE TABLE user_identities (
    provider     VARCHAR(20)  NOT NULL,
    provider_uid VARCHAR(255) NOT NULL,
    user_id      VARCHAR(36)  NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at   TIMESTAMP(6) NOT NULL,
    PRIMARY KEY (provider, provider_uid)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_user_identities_user ON user_identities (user_id);

CREATE TABLE notifications (
    id         VARCHAR(36) PRIMARY KEY,
    user_id    VARCHAR(36) NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       VARCHAR(50) NOT NULL,
    payload    TEXT        NOT NULL,
    created_at TIMESTAMP(6) NOT NULL,
    read_at    TIMESTAMP(6) NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_notifications_user_created ON notifications (user_id, created_at);
