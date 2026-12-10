-- Role claim for access tokens. NULL is a regular member; "admin" is granted
-- by an operator with SQL, never through the API.
ALTER TABLE users ADD COLUMN role VARCHAR(20);
