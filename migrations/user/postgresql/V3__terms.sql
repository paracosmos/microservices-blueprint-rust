-- Terms versions and the consent history (GDPR Art. 7(1)). Operators add
-- terms with SQL; published rows and history rows cannot be updated.
CREATE TABLE terms (
    id           VARCHAR(36)  PRIMARY KEY,
    kind         VARCHAR(20)  NOT NULL CHECK (kind IN ('TOS', 'PRIVACY', 'MARKETING')),
    version      VARCHAR(20)  NOT NULL,
    title        VARCHAR(200) NOT NULL,
    content      TEXT         NOT NULL,
    content_url  VARCHAR(500),
    required     BOOLEAN      NOT NULL,
    effective_at TIMESTAMPTZ  NOT NULL,
    created_at   TIMESTAMPTZ  NOT NULL,
    UNIQUE (kind, version),
    UNIQUE (kind, effective_at)
);

-- seq numbers a member's entries 1, 2, 3...; the newest per terms_id is the
-- current answer.
CREATE TABLE terms_consents (
    id          VARCHAR(36) PRIMARY KEY,
    user_id     VARCHAR(36) NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    seq         BIGINT      NOT NULL,
    terms_id    VARCHAR(36) NOT NULL REFERENCES terms (id),
    action      VARCHAR(10) NOT NULL CHECK (action IN ('agreed', 'withdrawn')),
    occurred_at TIMESTAMPTZ NOT NULL,
    UNIQUE (user_id, seq)
);
CREATE INDEX idx_terms_consents_user_terms ON terms_consents (user_id, terms_id, seq);

CREATE FUNCTION reject_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION '% rows are never updated', TG_TABLE_NAME;
END;
$$;
CREATE TRIGGER terms_no_update BEFORE UPDATE ON terms
    FOR EACH ROW EXECUTE FUNCTION reject_update();
CREATE TRIGGER terms_consents_no_update BEFORE UPDATE ON terms_consents
    FOR EACH ROW EXECUTE FUNCTION reject_update();
