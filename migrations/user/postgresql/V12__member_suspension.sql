-- When an administrator suspended the member; NULL means not suspended.
ALTER TABLE users ADD COLUMN suspended_at TIMESTAMPTZ;
