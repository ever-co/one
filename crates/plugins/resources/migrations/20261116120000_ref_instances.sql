-- Per-ref resource instances (spec 033 / H12 decision 2): a preview of a pull request or a branch
-- is a resource of the project's `preview` environment, with the template's name and the ref's
-- key (`pr:42`, `branch:feature/x`, as `PreviewRef::key`). Base resources keep `ref_key = ''`.
ALTER TABLE p_resources.resources
    ADD COLUMN IF NOT EXISTS ref_key    TEXT        NOT NULL DEFAULT '',
    -- The template resource (`res_…`) an instance copies.
    ADD COLUMN IF NOT EXISTS preview_of TEXT,
    ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ,
    -- Decision 17: its data is not exported before a destroy (recorded, audited at creation).
    ADD COLUMN IF NOT EXISTS disposable BOOLEAN     NOT NULL DEFAULT false;

-- A name is unique per environment and ref. Code that never sets `ref_key` writes '', so this
-- index holds exactly the old uniqueness for it, and the old index can go now.
CREATE UNIQUE INDEX IF NOT EXISTS resources_name_ref
    ON p_resources.resources (environment_id, name, ref_key) WHERE deleted_at IS NULL;
DROP INDEX IF EXISTS p_resources.resources_name;

-- A template's instances, for their removal when the template goes.
CREATE INDEX IF NOT EXISTS resources_preview_of
    ON p_resources.resources (preview_of) WHERE preview_of IS NOT NULL AND deleted_at IS NULL;
