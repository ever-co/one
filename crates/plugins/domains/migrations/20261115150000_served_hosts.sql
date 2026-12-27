-- Spec 027 / H06 decision 12a (address records): which node serves which host, at which
-- public addresses. The node's edge reports nothing; One records it when it sends a workload's
-- edge scope (`edge.apply`), replacing what it recorded for that workload on that node, so a
-- workload that moved, lost a route or was destroyed leaves no row behind. Automatic DNS writes
-- the `A`/`AAAA` records of a connected zone's served hosts from these rows.
--
-- `workload`  `<project>/<environment>/<resource>[@<instance>]`.
-- `v4`, `v6`  the node's public addresses as its agent reported them (checked to parse); a node
--             with `v6` only is IPv6-only and its hosts get `AAAA` records only.
CREATE TABLE p_domains.served_hosts (
    target_id    TEXT        NOT NULL,
    workspace_id TEXT        NOT NULL,
    workload     TEXT        NOT NULL,
    route        TEXT        NOT NULL,
    host         TEXT        NOT NULL,
    v4           TEXT[]      NOT NULL DEFAULT '{}',
    v6           TEXT[]      NOT NULL DEFAULT '{}',
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (target_id, workspace_id, workload, route, host)
);

CREATE INDEX served_hosts_workspace_host ON p_domains.served_hosts (workspace_id, host);
