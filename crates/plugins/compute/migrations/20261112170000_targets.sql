-- Compute targets (spec 024 / H03 decisions 4–6): the places workloads run, as the registry holds
-- them. A workspace's own targets carry its id; a platform target (Ever-managed capacity) has no
-- workspace and reaches workspaces only through `target_offers`.
CREATE TABLE IF NOT EXISTS p_compute.targets (
    id           TEXT        PRIMARY KEY,
    -- NULL = platform scope.
    workspace_id TEXT,
    kind         TEXT        NOT NULL CHECK (kind IN
                     ('node', 'node-pool', 'kubernetes', 'gitops', 'zero-runtime', 'vm-host', 'fake')),
    name         TEXT        NOT NULL,
    labels       JSONB       NOT NULL DEFAULT '{}',
    -- The kind's own settings (a node's `server_id`). Never a secret value.
    config       JSONB       NOT NULL DEFAULT '{}',
    -- What the target can do and has room for, as last computed.
    capabilities JSONB       NOT NULL DEFAULT '{}',
    capacity     JSONB       NOT NULL DEFAULT '{}',
    health       TEXT        NOT NULL DEFAULT 'unknown'
                     CHECK (health IN ('unknown', 'healthy', 'degraded', 'unreachable')),
    health_at    TIMESTAMPTZ,
    -- A node target is one server.
    server_id    TEXT        REFERENCES p_compute.servers(id),
    -- The enrolment of the target's own agent (decision 7b): a single-use token, stored as its
    -- SHA-256 hash, with the role it was issued for.
    agent_enroll_hash       TEXT,
    agent_enroll_role       TEXT,
    agent_enroll_expires_at TIMESTAMPTZ,
    created_by   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at   TIMESTAMPTZ
);
CREATE UNIQUE INDEX IF NOT EXISTS targets_name
    ON p_compute.targets (coalesce(workspace_id, '~platform'), name) WHERE deleted_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS targets_server
    ON p_compute.targets (server_id) WHERE server_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS targets_workspace
    ON p_compute.targets (workspace_id) WHERE deleted_at IS NULL;

-- Who a platform target is offered to: one workspace, or every workspace on a plan. An offer to
-- exactly one workspace and to no plan is dedicated capacity (decision 6). The isolation level is
-- the one the target enforces for that offer (spec 051: trusted < hardened < sandboxed < vm).
CREATE TABLE IF NOT EXISTS p_compute.target_offers (
    target_id       TEXT        NOT NULL REFERENCES p_compute.targets(id),
    plan            TEXT,
    workspace_id    TEXT,
    isolation_level TEXT        NOT NULL DEFAULT 'trusted'
                        CHECK (isolation_level IN ('trusted', 'hardened', 'sandboxed', 'vm')),
    created_by      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((plan IS NULL) <> (workspace_id IS NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS target_offers_workspace
    ON p_compute.target_offers (target_id, workspace_id) WHERE workspace_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS target_offers_plan
    ON p_compute.target_offers (target_id, plan) WHERE plan IS NOT NULL;
CREATE INDEX IF NOT EXISTS target_offers_by_workspace
    ON p_compute.target_offers (workspace_id) WHERE workspace_id IS NOT NULL;

-- A server that is deleted takes its node target with it, in the deleting statement's own
-- transaction, whichever code path deletes it (a person, a lapsed plan, a deleted team).
CREATE OR REPLACE FUNCTION p_compute.server_target_tombstone() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL THEN
        UPDATE p_compute.targets
           SET deleted_at = NEW.deleted_at
         WHERE server_id = NEW.id AND deleted_at IS NULL;
    END IF;
    RETURN NEW;
END
$$;

DROP TRIGGER IF EXISTS server_target_tombstone ON p_compute.servers;
CREATE TRIGGER server_target_tombstone
    AFTER UPDATE OF deleted_at ON p_compute.servers
    FOR EACH ROW EXECUTE FUNCTION p_compute.server_target_tombstone();

-- Backfill (decision 5): every live server is a node target. A server id is `srv_<ULID>`, so its
-- target is `tgt_<the same ULID>`. Servers of one team may share a name; targets may not, so
-- every server after the first of a name gets its id's tail appended.
INSERT INTO p_compute.targets (id, workspace_id, kind, name, config, server_id, created_by, created_at)
SELECT 'tgt_' || substr(s.id, 5),
       s.workspace_id,
       'node',
       CASE WHEN row_number() OVER (PARTITION BY s.workspace_id, s.name ORDER BY s.created_at, s.id) = 1
            THEN s.name
            ELSE s.name || '-' || right(s.id, 6) END,
       jsonb_build_object('server_id', s.id),
       s.id,
       s.created_by,
       s.created_at
  FROM p_compute.servers s
 WHERE s.deleted_at IS NULL
   AND NOT EXISTS (SELECT 1 FROM p_compute.targets t WHERE t.server_id = s.id)
ON CONFLICT DO NOTHING;
