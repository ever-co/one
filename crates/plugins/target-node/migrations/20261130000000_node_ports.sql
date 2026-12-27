-- Spec 027 / H06 decision 16: the node ports One allocated, one per layer-4 route of a
-- workload's scope on a server. A route keeps its port across rollouts, until it goes (or asks for
-- another); TLS routes that ask for the same port share it, told apart by SNI name.
--
-- `scope`     `<environment>/<resource>[@<instance>]`, as the node keys it.
-- `route`     the layer-4 route's name in the workload.
-- `asked`     whether the route named its port (only an asked port is shared).
-- `tls`       whether the route is TLS (`terminate` or `passthrough`).
CREATE TABLE p_target_node.node_ports (
    target_id    TEXT        NOT NULL,
    scope        TEXT        NOT NULL,
    route        TEXT        NOT NULL,
    workspace_id TEXT        NOT NULL,
    protocol     TEXT        NOT NULL CHECK (protocol IN ('tcp', 'udp')),
    node_port    INTEGER     NOT NULL CHECK (node_port BETWEEN 1024 AND 65535),
    asked        BOOLEAN     NOT NULL,
    tls          BOOLEAN     NOT NULL,
    allocated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (target_id, scope, route)
);

CREATE INDEX node_ports_port ON p_target_node.node_ports (target_id, protocol, node_port);
