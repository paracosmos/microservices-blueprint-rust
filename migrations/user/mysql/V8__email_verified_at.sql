-- When the member's email was last shown to belong to them: by an OAuth
-- provider that verified it (sign-up or a linked identity with the same
-- email). NULL for password sign-ups, which do not verify the email. Only a
-- verified account is linked to a provider sign-in automatically; otherwise
-- the member links by signing in the existing way first (pre-hijacking
-- defence).
ALTER TABLE users ADD COLUMN email_verified_at TIMESTAMP(6) NULL;
-- Every identity so far was made by an OAuth sign-up with that verified email.
UPDATE users SET email_verified_at = created_at
WHERE id IN (SELECT user_id FROM user_identities);
