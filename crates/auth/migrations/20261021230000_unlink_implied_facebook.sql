-- Facebook only implies that an email is verified. Until this change, a Facebook sign-in could start
-- an account from that address or join the account that had it, so a Facebook link made before
-- may belong to someone other than the address's owner (security walkthrough S3). Every Facebook
-- link goes, and the sessions Facebook opened end. People sign in by email link and connect
-- Facebook again from settings; from then on it signs them in.
DELETE FROM one_identities WHERE provider = 'facebook';
UPDATE one_sessions SET revoked_at = now() WHERE auth_method = 'facebook' AND revoked_at IS NULL;
