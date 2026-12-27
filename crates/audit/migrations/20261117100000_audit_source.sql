-- Spec 044 / H23 decision 22: the surface a change came through (`console`, `api`,
-- `assistant`, `schedule`, `system`, or one its writer names), so the log can be filtered by it,
-- and the index the paged, filtered reads of one team walk (newest id first). Expand-only; older
-- rows keep NULL.
ALTER TABLE one_audit ADD COLUMN IF NOT EXISTS source TEXT;
CREATE INDEX IF NOT EXISTS one_audit_workspace_id_desc ON one_audit (workspace_id, id DESC);
