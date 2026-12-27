-- Spec 044 / H23 decision 7: `key=value` labels on projects, as environments and resources have
-- them (spec 022 decision 26). Read by access conditions (`project.labels.<key>`). Expand only.
ALTER TABLE p_projects.projects
    ADD COLUMN IF NOT EXISTS labels JSONB NOT NULL DEFAULT '{}';
CREATE INDEX IF NOT EXISTS projects_labels
    ON p_projects.projects USING gin (labels jsonb_path_ops);
