-- What a preview was asked to deploy and why it failed (spec 033 / H12).
ALTER TABLE p_previews.previews
    -- An image built outside CI, by reference; `head_sha` is its commit.
    ADD COLUMN IF NOT EXISTS image      TEXT,
    -- The `previews.reconcile` or `previews.destroy` program working on it.
    ADD COLUMN IF NOT EXISTS program_id TEXT,
    -- Why it is `failed`, in words (never a log line, decision 20).
    ADD COLUMN IF NOT EXISTS reason     TEXT;
-- The deployment pipeline of each instance (`prg_…`), while it runs.
ALTER TABLE p_previews.members
    ADD COLUMN IF NOT EXISTS deploy_program TEXT;
