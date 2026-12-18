-- Who liked which post. A like is removed outright when it is taken back.
CREATE TABLE post_likes (
    post_id    TEXT NOT NULL REFERENCES posts (id),
    user_id    TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (post_id, user_id)
);
CREATE INDEX idx_post_likes_user ON post_likes (user_id, post_id);

-- Number of rows in post_likes for the post, changed in the same transaction.
ALTER TABLE posts ADD COLUMN like_count INTEGER NOT NULL DEFAULT 0 CHECK (like_count >= 0);
