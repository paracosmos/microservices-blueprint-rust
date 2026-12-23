-- Terms in other languages; the row in terms is the original, in Korean.
CREATE TABLE terms_translations (
    terms_id   VARCHAR(36)  NOT NULL REFERENCES terms (id),
    locale     VARCHAR(10)  NOT NULL,
    title      VARCHAR(200) NOT NULL,
    content    TEXT         NOT NULL,
    created_at TIMESTAMPTZ  NOT NULL,
    PRIMARY KEY (terms_id, locale)
);
CREATE TRIGGER terms_translations_no_update BEFORE UPDATE ON terms_translations
    FOR EACH ROW EXECUTE FUNCTION reject_update();

-- Language of the text the member saw; NULL means the original.
ALTER TABLE terms_consents ADD COLUMN locale VARCHAR(10);
