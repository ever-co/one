-- Spec 083 / H62: a request key answers its environment or resource only
-- to the caller that made it (the account) and only for the same request (sha-256 of the action
-- and its canonical input, without the key). A key written before this has neither and matches no
-- caller, so a repeat is refused (`request-key-mismatch`), never answered with another's object;
-- it expires within 30 days like any key. The index serves the bounded sweep of expired keys.
-- Expand only.
ALTER TABLE p_resources.request_keys ADD COLUMN IF NOT EXISTS caller TEXT NOT NULL DEFAULT '';
ALTER TABLE p_resources.request_keys ADD COLUMN IF NOT EXISTS fingerprint TEXT NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS request_keys_created ON p_resources.request_keys (created_at);
