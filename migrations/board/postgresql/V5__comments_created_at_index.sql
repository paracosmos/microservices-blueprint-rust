-- The administrators' comment list is ordered by the time of writing.
CREATE INDEX idx_comments_created_at ON comments (created_at, id);
