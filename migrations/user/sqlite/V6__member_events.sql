-- Version of the member snapshot sent to other services (user.member.changed).
-- Grows by one with every published change; consumers keep the highest.
ALTER TABLE users ADD COLUMN profile_version INTEGER NOT NULL DEFAULT 0;

-- Transactional outbox: written in the same transaction as the change,
-- published to the broker by a relay.
CREATE TABLE outbox_events (
    id           TEXT PRIMARY KEY,
    event_type   TEXT NOT NULL,
    body         TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    published_at TEXT
);
CREATE INDEX idx_outbox_pending ON outbox_events (published_at, created_at);
