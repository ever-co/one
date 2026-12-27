-- Image registries (spec 032 / H11, plan §1): the registries a workspace pushes to and pulls from,
-- the repositories and digests One wrote (retention scope, decision 30), and the workspace signing
-- keys (decision 31). Credentials and private keys are sealed with the installation's key ring and
-- declared for `ever-one reseal`; nothing here holds a secret in the clear.

-- One registry. `workspace_id` NULL is the built-in registry (one per installation). `provider` is
-- the kind of the provider plugin that opens it (`builtin`, `oci`, `fake`); `flavour` what kind of
-- registry it is. A workspace has at most one default push registry.
CREATE TABLE IF NOT EXISTS p_registry.registries (
    id                TEXT        PRIMARY KEY,           -- reg_<ULID>
    workspace_id      TEXT,
    name              TEXT        NOT NULL,
    provider          TEXT        NOT NULL,
    flavour           TEXT        NOT NULL CHECK (flavour IN ('builtin', 'dockerhub', 'ghcr', 'gitlab', 'ecr', 'gar', 'acr', 'quay', 'harbor', 'generic')),
    endpoint          TEXT        NOT NULL,
    namespace         TEXT,
    username          TEXT,
    credential_sealed TEXT,                              -- the secret half, sealed under 'registry:registry:<id>'
    ca_bundle         TEXT,
    default_push      BOOLEAN     NOT NULL DEFAULT false,
    allow_delete      BOOLEAN     NOT NULL DEFAULT false,
    created_by        TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at        TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS registries_name
    ON p_registry.registries (COALESCE(workspace_id, ''), lower(name)) WHERE deleted_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS registries_default_push
    ON p_registry.registries (COALESCE(workspace_id, '')) WHERE default_push AND deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS registries_workspace
    ON p_registry.registries (workspace_id) WHERE deleted_at IS NULL;

-- Repositories One created (retention prunes only these, never a repository someone else made).
CREATE TABLE IF NOT EXISTS p_registry.repositories (
    registry_id   TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    workspace_id  TEXT        NOT NULL,
    resource_id   TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (registry_id, name)
);

-- Digests One pushed, for retention and signatures.
CREATE TABLE IF NOT EXISTS p_registry.images (
    registry_id    TEXT        NOT NULL,
    repository     TEXT        NOT NULL,
    digest         TEXT        NOT NULL,
    build_id       TEXT,
    pushed_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    signature_ref  TEXT,
    deleted_at     TIMESTAMPTZ,
    PRIMARY KEY (registry_id, repository, digest)
);

-- Workspace signing keys (ECDSA P-256), the private half sealed under
-- 'registry:signing-key:<workspace_id>:<kid>'. A retired key still verifies what it signed.
CREATE TABLE IF NOT EXISTS p_registry.signing_keys (
    workspace_id        TEXT        NOT NULL,
    kid                 TEXT        NOT NULL,
    public_key_pem      TEXT        NOT NULL,
    private_key_sealed  TEXT        NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    retired_at          TIMESTAMPTZ,
    PRIMARY KEY (workspace_id, kid)
);
