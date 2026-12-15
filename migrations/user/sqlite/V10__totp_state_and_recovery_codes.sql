-- Two-step sign-in, next to the sealed secret of V9:
-- - totp_key_version: the version of the key that sealed totp_secret_enc
--   (APP__AUTH__MFA__KEY_VERSION), so keys can be rotated.
-- - totp_enabled_at: when TOTP was turned on; NULL means off.
-- - totp_last_used_step: the last accepted 30-second step; a code of that
--   step or an earlier one is refused, so a code works once (RFC 6238
--   section 5.2).
-- Secrets stored before this version were sealed with key version 1; when
-- they were turned on is not recorded, so the last update stands in.
ALTER TABLE users ADD COLUMN totp_key_version INTEGER;
ALTER TABLE users ADD COLUMN totp_enabled_at TEXT;
ALTER TABLE users ADD COLUMN totp_last_used_step INTEGER;
UPDATE users SET totp_key_version = 1, totp_enabled_at = updated_at
WHERE totp_secret_enc IS NOT NULL;

-- Single-use recovery codes for a lost authenticator (OWASP MFA Cheat
-- Sheet). Only the SHA-256 of each code is kept: a code carries 120 random
-- bits, so a plain approved hash resists offline guessing (NIST SP 800-63B,
-- look-up secrets of 112 bits or more). used_at is set when it is spent.
CREATE TABLE mfa_recovery_codes (
    user_id    TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    code_hash  TEXT NOT NULL,
    used_at    TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (user_id, code_hash)
);
