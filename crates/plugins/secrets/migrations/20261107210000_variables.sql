-- Variables for hosted resources (spec 030 / H09 decisions 3-7, 19, 22, 23). Expand only: the
-- Zero tables (`selections`) are untouched, and Zero's project and team secrets are not copied
-- here (the resolver reads them from their backend, decision 2).

-- One variable at one scope. Plain values (and plain file content) are sealed with the key ring,
-- bound to the row (`secrets-variables:{id}`); secret values live in a backend at the variable's
-- own slot (`<workspace>/var_<id>`), never here.
CREATE TABLE IF NOT EXISTS p_secrets.variables (
    id               TEXT        PRIMARY KEY,               -- var_<ULID>
    workspace_id     TEXT        NOT NULL,
    scope            TEXT        NOT NULL CHECK (scope IN ('workspace', 'project', 'environment', 'resource')),
    -- The project of project, environment and resource scope; the environment of environment
    -- and resource scope (copied from the resource, so one indexed read finds them).
    project_id       TEXT,
    environment_id   TEXT,
    -- Workspace and project scope may be narrowed to one environment name (`production`).
    environment_name TEXT,
    resource_id      TEXT,
    name             TEXT        NOT NULL,
    kind             TEXT        NOT NULL CHECK (kind IN ('plain', 'secret', 'reference', 'generated', 'external', 'file')),
    value_sealed     TEXT,
    -- The backend holding a secret, generated or secret-file value.
    backend          TEXT,
    -- external: {binding, path, key}.
    external         JSONB,
    -- reference (and a rendered file's template, sealed with the value when plain).
    expression       TEXT,
    -- generated: {type, …} (decision 14); never the value.
    generator        JSONB,
    -- file: {mount_path, mode, uid, gid, render, secret}.
    file             JSONB,
    phase            TEXT        NOT NULL DEFAULT 'runtime' CHECK (phase IN ('runtime', 'build', 'both')),
    inherit          BOOLEAN     NOT NULL DEFAULT false,
    multiline        BOOLEAN     NOT NULL DEFAULT false,
    literal          BOOLEAN     NOT NULL DEFAULT false,
    required         BOOLEAN     NOT NULL DEFAULT false,
    description      TEXT,
    position         INT         NOT NULL DEFAULT 0,
    version          BIGINT      NOT NULL DEFAULT 1,
    created_by       TEXT,
    updated_by       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at       TIMESTAMPTZ,
    CONSTRAINT variables_scope_shape CHECK (
           (scope = 'workspace'   AND project_id IS NULL AND environment_id IS NULL AND resource_id IS NULL)
        OR (scope = 'project'     AND project_id IS NOT NULL AND environment_id IS NULL AND resource_id IS NULL)
        OR (scope = 'environment' AND project_id IS NOT NULL AND environment_id IS NOT NULL
                                  AND resource_id IS NULL AND environment_name IS NULL)
        OR (scope = 'resource'    AND resource_id IS NOT NULL AND environment_name IS NULL)
    )
);
CREATE UNIQUE INDEX IF NOT EXISTS variables_name ON p_secrets.variables
    (workspace_id, scope, coalesce(project_id, ''), coalesce(environment_id, ''),
     coalesce(environment_name, ''), coalesce(resource_id, ''), name)
    WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS variables_resource ON p_secrets.variables (resource_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS variables_environment ON p_secrets.variables (environment_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS variables_project ON p_secrets.variables (workspace_id, project_id) WHERE deleted_at IS NULL;

-- Per-resource settings this plugin owns: predefined `EVER_ONE_*` values on or off (decision 13)
-- and what a configuration change does (decision 23).
CREATE TABLE IF NOT EXISTS p_secrets.resource_settings (
    resource_id   TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    predefined    BOOLEAN     NOT NULL DEFAULT true,
    config_change TEXT        NOT NULL DEFAULT 'notify' CHECK (config_change IN ('notify', 'redeploy', 'restart')),
    updated_by    TEXT,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- External secret managers bound to a workspace (decision 19). The credential is sealed with the
-- key ring, bound to the row (`secrets-bindings:{id}`); members see labels and key names only.
CREATE TABLE IF NOT EXISTS p_secrets.bindings (
    id                TEXT        PRIMARY KEY,              -- sbd_<ULID>
    workspace_id      TEXT        NOT NULL,
    backend           TEXT        NOT NULL,
    label             TEXT        NOT NULL,
    config            JSONB       NOT NULL DEFAULT '{}',
    credential_sealed TEXT,
    -- [{project_id, environment_ids: []}]: an empty list of environments means every one.
    assignments       JSONB       NOT NULL DEFAULT '[]',
    created_by        TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS bindings_label ON p_secrets.bindings (workspace_id, label) WHERE deleted_at IS NULL;

-- The last version seen of each referenced external key (the 15-minute poll, decision 22).
CREATE TABLE IF NOT EXISTS p_secrets.external_versions (
    binding_id TEXT        NOT NULL,
    path       TEXT        NOT NULL,
    key        TEXT        NOT NULL,
    version    TEXT        NOT NULL,
    checked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (binding_id, path, key)
);

-- Resources whose configuration differs from their current release's (decision 22).
CREATE TABLE IF NOT EXISTS p_secrets.drift (
    resource_id  TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    config_hash  TEXT        NOT NULL,
    release_hash TEXT        NOT NULL,
    names        TEXT[]      NOT NULL DEFAULT '{}',
    since        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS drift_workspace ON p_secrets.drift (workspace_id);
