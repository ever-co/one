-- The agent policy (spec 025 / H04): what a node collects and sends, masks,
-- how it takes updates, whether it may write, how often it is scanned. Set at four levels and
-- resolved most specific first: the node, its groups, the workspace's rules, the workspace's
-- default. Each level is a JSON object in which an absent key leaves the value to the next
-- level, `null` clears it and a value sets it (`ever_one_node_proto::policy::PolicyLevel`).
--
-- servers.policy               the node's own level.
-- server_groups.policy         a group's level, for every server its selector matches.
-- p_compute.policy_rules       a workspace's selectors with a level, in `position` order.
-- p_compute.workspace_policies a workspace's default level.
ALTER TABLE p_compute.servers
    ADD COLUMN policy JSONB NOT NULL DEFAULT '{}'::jsonb;

ALTER TABLE p_compute.server_groups
    ADD COLUMN policy JSONB NOT NULL DEFAULT '{}'::jsonb;

CREATE TABLE p_compute.policy_rules (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    selector      TEXT        NOT NULL,
    position      INTEGER     NOT NULL DEFAULT 0,
    policy        JSONB       NOT NULL DEFAULT '{}'::jsonb,
    created_by    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);

CREATE TABLE p_compute.workspace_policies (
    workspace_id  TEXT        PRIMARY KEY,
    policy        JSONB       NOT NULL DEFAULT '{}'::jsonb,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
