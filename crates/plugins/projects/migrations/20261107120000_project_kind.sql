-- Spec 022 / H01 decision 3: a project is a Zero project (a data repo; every existing row) or an
-- app project (no data repo; its resources name their own sources). Expand only.
ALTER TABLE p_projects.projects
    ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'zero' CHECK (kind IN ('zero', 'app'));
-- One project per repository per workspace (20261020150100) still holds for Zero projects; app
-- projects have no repository (their provider, owner and repo columns are empty), so the rule is
-- scoped to Zero rows.
CREATE UNIQUE INDEX IF NOT EXISTS projects_one_repo_per_workspace_zero
    ON p_projects.projects (workspace_id, provider, lower(owner), lower(repo)) WHERE kind = 'zero';
DROP INDEX IF EXISTS p_projects.projects_one_repo_per_workspace;
