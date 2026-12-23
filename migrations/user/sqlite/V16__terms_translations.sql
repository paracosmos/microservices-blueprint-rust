-- Terms in other languages; the row in terms is the original, in Korean.
CREATE TABLE terms_translations (
    terms_id   TEXT NOT NULL REFERENCES terms (id),
    locale     TEXT NOT NULL,
    title      TEXT NOT NULL,
    content    TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (terms_id, locale)
);
CREATE TRIGGER terms_translations_no_update BEFORE UPDATE ON terms_translations
BEGIN
    SELECT RAISE(ABORT, 'terms_translations rows are never updated');
END;

-- Language of the text the member saw; NULL means the original.
ALTER TABLE terms_consents ADD COLUMN locale TEXT;
