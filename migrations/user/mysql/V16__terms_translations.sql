-- Terms in other languages; the row in terms is the original, in Korean.
CREATE TABLE terms_translations (
    terms_id   VARCHAR(36)  NOT NULL,
    locale     VARCHAR(10)  NOT NULL,
    title      VARCHAR(200) NOT NULL,
    content    MEDIUMTEXT   NOT NULL,
    created_at TIMESTAMP(6) NOT NULL,
    PRIMARY KEY (terms_id, locale),
    FOREIGN KEY (terms_id) REFERENCES terms (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;
CREATE TRIGGER terms_translations_no_update BEFORE UPDATE ON terms_translations FOR EACH ROW
    SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'terms_translations rows are never updated';

-- Language of the text the member saw; NULL means the original.
ALTER TABLE terms_consents ADD COLUMN locale VARCHAR(10) NULL;
