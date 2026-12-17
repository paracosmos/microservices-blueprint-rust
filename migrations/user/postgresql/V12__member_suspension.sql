-- When an administrator suspended the member; NULL means not suspended.
ALTER TABLE users ADD COLUMN suspended_at TIMESTAMPTZ;
-- The administrators' member list is ordered by sign-up time.
CREATE INDEX idx_users_created_at ON users (created_at, id);
