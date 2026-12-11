-- Read model: a copy of each member's public profile, kept from the
-- user.member.changed events, so posts and comments show the current
-- nickname without calling user. version is the highest snapshot applied.
CREATE TABLE member_profiles (
    user_id    TEXT    PRIMARY KEY,
    -- NULL once the member is purged.
    nickname   TEXT,
    status     TEXT    NOT NULL CHECK (status IN ('active', 'withdrawn', 'deleted')),
    version    INTEGER NOT NULL,
    updated_at TEXT    NOT NULL
);
