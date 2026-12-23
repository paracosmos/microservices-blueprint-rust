-- The language (BCP 47 tag) a member gets mail and push notifications in.
ALTER TABLE users ADD COLUMN locale VARCHAR(10) NOT NULL DEFAULT 'ko';
