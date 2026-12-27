-- Attached Kubernetes clusters (spec 028 / H07 decisions 4–8). One row per `kubernetes` target of
-- the compute registry (`p_compute.targets`, kind `kubernetes`): the registry holds the target,
-- this table holds how Ever One reaches the cluster and what it found there.
CREATE TABLE IF NOT EXISTS p_kubernetes.clusters (
    -- The target's id in the compute registry (`tgt_<ULID>`).
    target_id       TEXT        PRIMARY KEY,
    -- NULL = platform scope (staff only).
    workspace_id    TEXT,
    name            TEXT        NOT NULL,
    -- How Ever One reaches the cluster: the cluster dials out (`agent`), Ever One calls its API
    -- server with a stored credential (`token`), or Ever One runs inside it (`in-cluster`).
    mode            TEXT        NOT NULL CHECK (mode IN ('agent', 'token', 'in-cluster')),
    -- Token mode: the API server's address, and the address its host resolved to when it was
    -- attached (every later call goes to that address, never to a fresh lookup).
    api_server      TEXT,
    api_host        TEXT,
    api_port        INT,
    api_ip          TEXT,
    tls_server_name TEXT,
    -- The cluster's CA (PEM, public data).
    ca_pem          TEXT,
    -- The credential, sealed (declared in the plugin's `sealed_columns`): a bearer token, or a
    -- client certificate with its key. Never returned, logged or put in an event.
    credential_kind   TEXT      CHECK (credential_kind IN ('token', 'client-certificate')),
    credential_sealed TEXT,
    -- `managed`: Ever One creates a namespace per project environment. `precreated`: a person
    -- prepared the namespaces and bound the workloads role in each.
    namespace_scope TEXT        NOT NULL DEFAULT 'managed'
                        CHECK (namespace_scope IN ('managed', 'precreated')),
    -- `precreated`: the namespaces a person prepared (names only).
    precreated_namespaces JSONB NOT NULL DEFAULT '[]',
    -- How routes and certificates are published (decisions 15, 16); NULL = decided by discovery.
    route_api       TEXT        CHECK (route_api IN ('gateway', 'ingress', 'none')),
    gateway_ref     TEXT,
    ingress_class   TEXT,
    cluster_issuer  TEXT,
    tls_mode        TEXT        NOT NULL DEFAULT 'cert-manager'
                        CHECK (tls_mode IN ('cert-manager', 'upstream-terminated', 'custom-only')),
    -- Addresses workloads may reach besides the public internet; node selection for workloads.
    egress_allow    JSONB       NOT NULL DEFAULT '[]',
    node_selector   JSONB       NOT NULL DEFAULT '{}',
    tolerations     JSONB       NOT NULL DEFAULT '[]',
    quota_enabled       BOOLEAN NOT NULL DEFAULT true,
    limit_range_enabled BOOLEAN NOT NULL DEFAULT true,
    -- Spec H11's Kubernetes builder may run build pods here.
    builds_enabled      BOOLEAN NOT NULL DEFAULT false,
    -- What discovery found (version, nodes, classes, operators, probes). Never a secret.
    facts           JSONB       NOT NULL DEFAULT '{}',
    discovered_at   TIMESTAMPTZ,
    -- The last validation report (version window, missing permissions, probes).
    validation      JSONB,
    validated_at    TIMESTAMPTZ,
    -- Where the attach stands. `attaching` until the attach program activates it.
    state           TEXT        NOT NULL DEFAULT 'attaching'
                        CHECK (state IN ('attaching', 'active', 'detached')),
    -- Discovery passes that failed in a row; three make the target `unreachable`.
    misses          INT         NOT NULL DEFAULT 0,
    created_by      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    detached_at     TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS clusters_workspace
    ON p_kubernetes.clusters (workspace_id) WHERE detached_at IS NULL;
