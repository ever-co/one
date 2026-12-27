-- Facebook only implies that an email is verified. Until the S3 fix, a Facebook sign-in could start
-- an account from an address or join the account that had it, so whoever held a Facebook profile
-- naming someone's address could be in their account. From that session they could make other
-- ways in: an API key, a CLI device login or an MCP grant (both are API keys), and a GitHub or
-- Google link (`?link=1`). Removing the Facebook link (the next migration) ends none of those, so
-- this closes them first, for every account Facebook ever held (a Facebook link, or a session
-- Facebook opened), from the first time it did:
--   - every session ends, whatever opened it;
--   - every API key is revoked (an MCP grant ends at its next refresh, when it finds its key
--     revoked);
--   - every identity linked since Facebook first held the account goes, Facebook's included;
--   - OAuth round trips that would link an identity to the account are dropped.
-- An account Facebook started (created in the same transaction as its Facebook link or session)
-- that was never signed into by email link is closed, and its addresses are released, so the
-- address's owner signing in by email link starts an account of their own rather than the one
-- someone else prepared. Its rows stay, marked deleted, for an operator to review.
-- Approved device codes not yet exchanged are denied by the cli plugin's own migration. Owners of
-- these accounts should review their teams' members, invitations and webhooks (rollout notes).
--
-- Versioned before `unlink_implied_facebook`, so on a fresh database it runs while the Facebook
-- links still say when Facebook first held each account. On a database where that migration
-- already ran, the sessions Facebook opened (revoked, but kept) still say so.
CREATE TEMP TABLE facebook_held ON COMMIT DROP AS
SELECT account_id, min(at) AS since
  FROM (SELECT account_id, created_at AS at FROM one_identities WHERE provider = 'facebook'
        UNION ALL
        SELECT account_id, created_at FROM one_sessions WHERE auth_method = 'facebook') f
 GROUP BY account_id;

-- Started by Facebook: the account, its Facebook link and its first session are written in one
-- transaction, so they share its now().
CREATE TEMP TABLE facebook_started ON COMMIT DROP AS
SELECT a.id
  FROM one_accounts a
  JOIN facebook_held h ON h.account_id = a.id
 WHERE a.deleted_at IS NULL
   AND (EXISTS (SELECT 1 FROM one_identities i
                 WHERE i.account_id = a.id AND i.provider = 'facebook'
                   AND i.created_at = a.created_at)
        OR EXISTS (SELECT 1 FROM one_sessions s
                    WHERE s.account_id = a.id AND s.auth_method = 'facebook'
                      AND s.created_at = a.created_at))
   AND NOT EXISTS (SELECT 1 FROM one_sessions s
                    WHERE s.account_id = a.id AND s.auth_method = 'email');

UPDATE one_sessions s SET revoked_at = now()
  FROM facebook_held h
 WHERE s.account_id = h.account_id AND s.revoked_at IS NULL;

UPDATE one_api_keys k SET revoked_at = now()
  FROM facebook_held h
 WHERE k.account_id = h.account_id AND k.revoked_at IS NULL;

DELETE FROM one_identities i
 USING facebook_held h
 WHERE i.account_id = h.account_id
   AND (i.provider = 'facebook' OR i.created_at >= h.since);

DELETE FROM one_oauth_states o
 USING facebook_held h
 WHERE o.link_account_id = h.account_id;

DELETE FROM one_emails e
 USING facebook_started f
 WHERE e.account_id = f.id;

UPDATE one_accounts a SET deleted_at = now(), name = '', avatar_url = NULL
  FROM facebook_started f
 WHERE a.id = f.id;
