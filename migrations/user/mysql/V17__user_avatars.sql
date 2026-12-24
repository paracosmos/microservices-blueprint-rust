-- Profile photos, one a source: UPLOAD for the member's own, or the provider
-- as in user_identities. user_id names a member without a constraint: the row
-- of an upload outlives a purged member until its file is deleted.
CREATE TABLE user_avatars (
    user_id    VARCHAR(36)   NOT NULL,
    source     VARCHAR(20)   NOT NULL,
    url        VARCHAR(2048) NOT NULL,
    -- False while the file of an upload may not be stored; such a photo is not shown.
    ready      BOOLEAN       NOT NULL,
    created_at TIMESTAMP(6)  NOT NULL,
    updated_at TIMESTAMP(6)  NOT NULL,
    PRIMARY KEY (user_id, source)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
