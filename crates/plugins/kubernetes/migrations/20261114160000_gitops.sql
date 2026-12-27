-- GitOps targets (spec 028 / H07 decision 27): a repository a GitOps controller applies, as a
-- `gitops` target of the compute registry. Ever One proposes each release as a change request on
-- it (decision 28) through one of the workspace's repository connections; the credential stays
-- with the connection (the `sources` plugin), never here.
CREATE TABLE IF NOT EXISTS p_kubernetes.gitops_targets (
    -- The target's id in the compute registry (`tgt_<ULID>`).
    target_id       TEXT        PRIMARY KEY,
    -- NULL = platform scope (staff only, decision 30).
    workspace_id    TEXT,
    name            TEXT        NOT NULL,
    -- The workspace connection the repository is written through (`con_…`), its host and the
    -- repository (`owner/name`).
    connection      TEXT        NOT NULL,
    host            TEXT        NOT NULL,
    repository      TEXT        NOT NULL,
    branch          TEXT        NOT NULL DEFAULT 'main',
    -- Where under the repository's root the files go (`''` = the root).
    path            TEXT        NOT NULL DEFAULT '',
    layout          TEXT        NOT NULL CHECK (layout IN ('flat', 'fleet-v1')),
    controller      TEXT        NOT NULL CHECK (controller IN ('argocd', 'flux', 'none')),
    auto_merge      BOOLEAN     NOT NULL DEFAULT false,
    -- A `kubernetes` target with read access that shows what the controller applied (decision 29).
    observer_target_id TEXT,
    created_by      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at      TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS gitops_targets_name
    ON p_kubernetes.gitops_targets (workspace_id, name) WHERE deleted_at IS NULL;
