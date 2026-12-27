-- Spec 034 / H13 plan §1: volumes, their snapshots, transfers, storage pools and mounts.

-- One row per `volume` resource; a per-replica volume's children (decision 5) are rows of their
-- own, keyed `<parent id>-<replica>`, with `parent_id` and `replica` set.
CREATE TABLE IF NOT EXISTS p_volumes.volumes (
    resource_id     TEXT        PRIMARY KEY,
    parent_id       TEXT        REFERENCES p_volumes.volumes (resource_id),
    replica         INT         CHECK (replica >= 0),
    workspace_id    TEXT        NOT NULL,
    target_id       TEXT,
    -- The node it lives on, for node volumes.
    node_target_id  TEXT,
    driver          TEXT        NOT NULL CHECK (driver IN ('dir', 'image', 'pvc', 'fake')),
    -- The node pool or the Kubernetes storage class (decision 7).
    pool            TEXT,
    size_gib        INT         NOT NULL CHECK (size_gib BETWEEN 1 AND 16384),
    access          TEXT        NOT NULL DEFAULT 'node'
                                CHECK (access IN ('exclusive', 'node', 'shared')),
    per_replica     BOOLEAN     NOT NULL DEFAULT false,
    encrypted       BOOLEAN     NOT NULL DEFAULT false,
    -- The LUKS key, sealed with the installation's key ring (associated data
    -- `volumes:<resource_id>:<key_version>`); never a plain value.
    key_sealed      TEXT,
    key_version     INT         NOT NULL DEFAULT 0,
    io_limits       JSONB,
    -- Its name on the target: `ever-<id>`, or an adopted volume's own name.
    external_name   TEXT,
    state           TEXT        NOT NULL DEFAULT 'pending'
                                CHECK (state IN ('pending', 'creating', 'available', 'locked',
                                                 'resizing', 'snapshotting', 'restoring', 'moving',
                                                 'retained', 'deleting', 'deleted', 'failed')),
    used_bytes      BIGINT,
    used_inodes     BIGINT,
    used_at         TIMESTAMPTZ,
    last_error      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((parent_id IS NULL) = (replica IS NULL)),
    CHECK (encrypted OR key_sealed IS NULL)
);
CREATE INDEX IF NOT EXISTS volumes_workspace ON p_volumes.volumes (workspace_id);
CREATE INDEX IF NOT EXISTS volumes_node ON p_volumes.volumes (node_target_id)
    WHERE node_target_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS p_volumes.snapshots (
    id              TEXT        PRIMARY KEY,
    volume_id       TEXT        NOT NULL REFERENCES p_volumes.volumes (resource_id),
    kind            TEXT        NOT NULL CHECK (kind IN ('native', 'archive', 'csi')),
    location        TEXT        NOT NULL CHECK (location IN ('node', 'cluster', 'storage')),
    location_ref    TEXT        NOT NULL,
    size_bytes      BIGINT,
    consistency     TEXT        NOT NULL DEFAULT 'crash' CHECK (consistency IN ('crash', 'app')),
    reason          TEXT        NOT NULL
                                CHECK (reason IN ('manual', 'pre-grow', 'pre-restore', 'pre-move',
                                                  'pre-reset', 'pre-release')),
    manual          BOOLEAN     NOT NULL,
    state           TEXT        NOT NULL,
    key_version     INT,
    created_by      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS snapshots_volume ON p_volumes.snapshots (volume_id, created_at);

-- A ticket is stored as its SHA-256 only: the secret goes to the two agents once (decision 30).
CREATE TABLE IF NOT EXISTS p_volumes.transfers (
    id                  TEXT        PRIMARY KEY,
    volume_id           TEXT        NOT NULL,
    program_id          TEXT,
    mode                TEXT        NOT NULL CHECK (mode IN ('move', 'clone', 'restore', 'export')),
    source_target       TEXT        NOT NULL,
    dest_target         TEXT        NOT NULL,
    dest_volume_id      TEXT,
    ticket_hash         TEXT        NOT NULL,
    ticket_expires_at   TIMESTAMPTZ NOT NULL,
    ticket_used_at      TIMESTAMPTZ,
    path                TEXT        CHECK (path IN ('direct', 'relay')),
    pass                INT         NOT NULL DEFAULT 0,
    bytes_total         BIGINT,
    bytes_done          BIGINT      NOT NULL DEFAULT 0,
    files_total         BIGINT,
    files_done          BIGINT      NOT NULL DEFAULT 0,
    started_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at            TIMESTAMPTZ,
    outcome             TEXT
);
CREATE INDEX IF NOT EXISTS transfers_volume ON p_volumes.transfers (volume_id, started_at);

-- A node's storage pools (decision 7): the engine's data root (`default`) and registered paths.
CREATE TABLE IF NOT EXISTS p_volumes.pools (
    target_id       TEXT        NOT NULL,
    name            TEXT        NOT NULL,
    path            TEXT        NOT NULL,
    fs_type         TEXT,
    capacity_bytes  BIGINT,
    free_bytes      BIGINT,
    reflink         BOOLEAN,
    project_quota   BOOLEAN,
    is_default      BOOLEAN     NOT NULL DEFAULT false,
    reported_at     TIMESTAMPTZ,
    PRIMARY KEY (target_id, name)
);

-- Who mounts a volume now: derived from the current releases.
CREATE TABLE IF NOT EXISTS p_volumes.mounts (
    volume_id               TEXT    NOT NULL,
    consumer_resource_id    TEXT    NOT NULL,
    process                 TEXT    NOT NULL,
    path                    TEXT    NOT NULL,
    read_only               BOOLEAN NOT NULL,
    release_id              TEXT    NOT NULL,
    PRIMARY KEY (volume_id, consumer_resource_id, process, path)
);
