-- Web push subscriptions (W3C Push API). One row per browser endpoint; an
-- endpoint subscribed again moves to the new member. Sends skip inactive rows.
-- The endpoint compares byte for byte, like the URL path it holds.
CREATE TABLE push_subscriptions (
    id         VARCHAR(36)  PRIMARY KEY,
    user_id    VARCHAR(36)  NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    endpoint   VARCHAR(500) COLLATE utf8mb4_bin NOT NULL UNIQUE,
    p256dh     VARCHAR(255) NOT NULL,
    auth       VARCHAR(255) NOT NULL,
    active     BOOLEAN      NOT NULL,
    created_at TIMESTAMP(6) NOT NULL,
    updated_at TIMESTAMP(6) NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_push_subscriptions_user_active ON push_subscriptions (user_id, active, updated_at, id);
