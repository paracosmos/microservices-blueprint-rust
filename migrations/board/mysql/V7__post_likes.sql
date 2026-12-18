-- Who liked which post. A like is removed outright when it is taken back.
CREATE TABLE post_likes (
    post_id    VARCHAR(36)  NOT NULL,
    user_id    VARCHAR(36)  NOT NULL,
    created_at TIMESTAMP(6) NOT NULL,
    PRIMARY KEY (post_id, user_id),
    CONSTRAINT fk_post_likes_post FOREIGN KEY (post_id) REFERENCES posts (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE INDEX idx_post_likes_user ON post_likes (user_id, post_id);

-- Number of rows in post_likes for the post, changed in the same transaction.
ALTER TABLE posts ADD COLUMN like_count BIGINT NOT NULL DEFAULT 0 CHECK (like_count >= 0);
