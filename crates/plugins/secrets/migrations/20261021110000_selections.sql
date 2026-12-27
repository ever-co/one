-- Which secrets backend a project (scope = project id) or the team (scope = '_team') uses.
-- A project's choice is written Git-first to its data repo's ever.yml and mirrored here; the team
-- default lives only here (Zero's workspace ever.yml has no key for it).
CREATE TABLE IF NOT EXISTS p_secrets.selections (
    workspace_id TEXT        NOT NULL,
    scope        TEXT        NOT NULL,
    backend      TEXT        NOT NULL,
    updated_by   TEXT,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, scope)
);
