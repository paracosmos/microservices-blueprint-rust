-- Read model: a copy of each member's public profile, kept from the
-- user.member.changed events, so posts and comments show the current
-- nickname without calling user. version is the highest snapshot applied.
CREATE TABLE member_profiles (
    user_id    VARCHAR(36)  PRIMARY KEY,
    -- NULL once the member is purged.
    nickname   VARCHAR(50)  NULL,
    status     VARCHAR(20)  NOT NULL CHECK (status IN ('active', 'withdrawn', 'deleted')),
    version    BIGINT       NOT NULL,
    updated_at TIMESTAMP(6) NOT NULL
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
