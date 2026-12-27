-- Spec 044 / H23: the scope an audited change acted in (the project, environment and resource of
-- the object a hosting action was checked on), so a reader scoped to a project sees its rows and a
-- filter finds them. Expand-only; older rows keep NULL.
ALTER TABLE one_audit ADD COLUMN IF NOT EXISTS project_id TEXT;
ALTER TABLE one_audit ADD COLUMN IF NOT EXISTS environment_id TEXT;
ALTER TABLE one_audit ADD COLUMN IF NOT EXISTS resource_id TEXT;
CREATE INDEX IF NOT EXISTS one_audit_scope ON one_audit (workspace_id, project_id, at DESC);
