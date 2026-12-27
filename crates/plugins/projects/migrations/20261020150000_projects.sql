-- Projects: Postgres MIRRORS addresses; Git (the ever-workspace registry + each data repo) is
-- canonical and the mirror never overrides it (R9). No content, no tokens, ever.

-- The team's `ever-workspace` registry repo (one per workspace).
CREATE TABLE IF NOT EXISTS p_projects.registries (
    workspace_id     TEXT        PRIMARY KEY REFERENCES one_workspaces(id) ON DELETE CASCADE,
    provider         TEXT        NOT NULL,
    owner            TEXT        NOT NULL,
    repo             TEXT        NOT NULL,
    branch           TEXT        NOT NULL DEFAULT 'main',
    last_synced_sha  TEXT,
    last_synced_at   TIMESTAMPTZ,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- One registered project = a pointer to its own data repo (one project ⇄ one data repo).
CREATE TABLE IF NOT EXISTS p_projects.projects (
    id             TEXT        PRIMARY KEY,
    workspace_id   TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    slug           TEXT        NOT NULL,
    name           TEXT        NOT NULL,
    provider       TEXT        NOT NULL,
    owner          TEXT        NOT NULL,
    repo           TEXT        NOT NULL,
    branch         TEXT        NOT NULL DEFAULT 'main',
    -- provisioning | active | dangling | archived (R42)
    status         TEXT        NOT NULL DEFAULT 'provisioning',
    visibility     TEXT        NOT NULL DEFAULT 'private',
    deploy_target  TEXT,
    renderer       TEXT,
    seeded_from    TEXT,
    registry_path  TEXT        NOT NULL,
    -- Whether the registry entry is committed (false when no registry repo is connected yet).
    registry_committed BOOLEAN NOT NULL DEFAULT false,
    created_by     TEXT        REFERENCES one_accounts(id) ON DELETE SET NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, slug)
);
CREATE UNIQUE INDEX IF NOT EXISTS projects_one_repo
    ON p_projects.projects (provider, lower(owner), lower(repo));
CREATE INDEX IF NOT EXISTS projects_workspace ON p_projects.projects (workspace_id, created_at DESC);

-- The data-repo watch: which pushes re-render which project (R50–R55).
CREATE TABLE IF NOT EXISTS p_projects.watches (
    id                 TEXT        PRIMARY KEY,
    project_id         TEXT        NOT NULL REFERENCES p_projects.projects(id) ON DELETE CASCADE,
    workspace_id       TEXT        NOT NULL,
    provider           TEXT        NOT NULL,
    installation       TEXT,
    owner              TEXT        NOT NULL,
    repo               TEXT        NOT NULL,
    watched_ref        TEXT        NOT NULL DEFAULT 'refs/heads/main',
    last_rendered_sha  TEXT,
    -- active | suspended | uninstalled
    status             TEXT        NOT NULL DEFAULT 'active',
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (project_id, watched_ref)
);
CREATE INDEX IF NOT EXISTS watches_repo ON p_projects.watches (provider, lower(owner), lower(repo));

-- Every re-render/re-bake decision: the audit trail and the metering basis (R52, D18).
CREATE TABLE IF NOT EXISTS p_projects.rerender_events (
    id          TEXT        PRIMARY KEY,
    watch_id    TEXT        NOT NULL REFERENCES p_projects.watches(id) ON DELETE CASCADE,
    sha         TEXT        NOT NULL,
    -- content | structural | mixed
    class       TEXT        NOT NULL,
    -- revalidate | rebake
    action      TEXT        NOT NULL,
    -- webhook | reconciler
    trigger     TEXT        NOT NULL,
    -- accepted | ignored | failed
    outcome     TEXT        NOT NULL,
    detail      JSONB       NOT NULL DEFAULT '{}',
    at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (watch_id, sha, trigger)
);
CREATE INDEX IF NOT EXISTS rerender_events_watch ON p_projects.rerender_events (watch_id, at DESC);
