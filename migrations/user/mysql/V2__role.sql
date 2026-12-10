-- Role claim for access tokens. NULL is a regular member; "admin" is granted
-- by an operator with SQL, never through the API.
ALTER TABLE users ADD COLUMN role VARCHAR(20) CHECK (role IS NULL OR role = 'admin');

-- Compare emails byte for byte, like PostgreSQL and SQLite. The default
-- collation ignores accents, so another spelling would reach the same
-- account while the sign-in limit counted it separately.
ALTER TABLE users MODIFY email VARCHAR(254) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin;
