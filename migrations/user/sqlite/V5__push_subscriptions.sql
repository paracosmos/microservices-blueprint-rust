-- Web push subscriptions (W3C Push API). One row per browser endpoint; an
-- endpoint subscribed again moves to the new member. Sends skip inactive rows.
CREATE TABLE push_subscriptions (
    id         TEXT    PRIMARY KEY,
    user_id    TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    endpoint   TEXT    NOT NULL UNIQUE,
    p256dh     TEXT    NOT NULL,
    auth       TEXT    NOT NULL,
    active     BOOLEAN NOT NULL,
    created_at TEXT    NOT NULL,
    updated_at TEXT    NOT NULL
);
CREATE INDEX idx_push_subscriptions_user_active ON push_subscriptions (user_id, active, updated_at, id);
