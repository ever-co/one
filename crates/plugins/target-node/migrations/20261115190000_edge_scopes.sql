-- Spec 027 / H06 decision 16: the scope of its edge the node target last sent each
-- node for a workload, so that a binding change sends it again with the routes' new hosts, without
-- a rollout. The node cannot be asked for it back; what runs is what was sent, not the resource's
-- current spec. A destroyed workload's row goes with its empty scope.
--
-- `scope`     `<environment>/<resource>[@<instance>]`, as the node keys it.
-- `subject`   the workload's subject (workspace, project, environment, resource, instance).
-- `declared`  each route's name with the hosts its spec names: `{"<route>": ["<host>", …]}`.
-- `state`     the `EdgeState` sent (routes, upstreams, settings); no secret is ever in it.
CREATE TABLE p_target_node.edge_scopes (
    target_id    TEXT        NOT NULL,
    scope        TEXT        NOT NULL,
    workspace_id TEXT        NOT NULL,
    environment  TEXT        NOT NULL,
    resource     TEXT        NOT NULL,
    subject      JSONB       NOT NULL,
    declared     JSONB       NOT NULL,
    state        JSONB       NOT NULL,
    generation   BIGINT      NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (target_id, scope)
);

CREATE INDEX edge_scopes_resource ON p_target_node.edge_scopes (workspace_id, environment, resource);
