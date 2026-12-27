-- Workspace placement policies (spec 024 / H03 decision 9a): which targets a workspace's
-- resources may be placed on. Versioned: setting the policy writes a new row, the newest version
-- applies to the next placement, and older versions stay for audit. A workspace without a row
-- allows everything placement validation allows.
CREATE TABLE IF NOT EXISTS p_compute.placement_policies (
    workspace_id              TEXT        NOT NULL,
    version                   INT         NOT NULL,
    -- NULL = every kind / every region.
    allowed_target_kinds      TEXT[],
    allowed_regions           TEXT[],
    -- The least isolation a platform target's offer must state (spec 051's levels).
    min_isolation             TEXT        CHECK (min_isolation IS NULL OR min_isolation IN
                                  ('trusted', 'hardened', 'sandboxed', 'vm')),
    -- The most a target may state as its hourly cost, in millionths of a dollar.
    max_hourly_cost_micro_usd BIGINT      CHECK (max_hourly_cost_micro_usd IS NULL
                                  OR max_hourly_cost_micro_usd >= 0),
    created_by                TEXT        NOT NULL,
    created_at                TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, version)
);
