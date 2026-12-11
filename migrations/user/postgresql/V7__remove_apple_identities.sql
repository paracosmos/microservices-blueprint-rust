-- Apple sign-in was removed; its identities can no longer sign in.
DELETE FROM user_identities WHERE provider = 'APPLE';
