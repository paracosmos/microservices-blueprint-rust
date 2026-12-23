-- The language (BCP 47 tag) a member gets mail and push notifications in.
ALTER TABLE users ADD COLUMN locale TEXT NOT NULL DEFAULT 'ko';
