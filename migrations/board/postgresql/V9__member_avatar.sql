-- Address of the member's photo; NULL without one.
ALTER TABLE member_profiles ADD COLUMN avatar_url VARCHAR(2048);
