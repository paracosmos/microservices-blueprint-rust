-- When an administrator suspended the member; NULL means not suspended.
ALTER TABLE users ADD COLUMN suspended_at TIMESTAMP(6) NULL;
