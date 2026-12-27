-- Spec 083 / H62: a request key is its caller's own. The key
-- becomes (workspace_id, caller, key), so another member who uses the same key first neither
-- answers nor blocks a caller's call (a deploy flow's next key). The table is new
-- (20261113210000) and no release wrote it; on a database that has rows, every (workspace_id,
-- key) is unique already, so every (workspace_id, caller, key) is too, and a row written before
-- the caller column (caller '') matches no caller.
CREATE UNIQUE INDEX IF NOT EXISTS request_keys_per_caller
    ON p_resources.request_keys (workspace_id, caller, key);
ALTER TABLE p_resources.request_keys DROP CONSTRAINT IF EXISTS request_keys_pkey;
ALTER TABLE p_resources.request_keys
    ADD CONSTRAINT request_keys_pkey PRIMARY KEY USING INDEX request_keys_per_caller;
