-- Spec 027 / H06 decision 7a: a route's maintenance flag. Runtime state kept per
-- (resource, route), outside the release: setting or clearing it sends the resource's edge scope
-- to its nodes again, without a deploy. A cleared flag keeps who cleared it and when.
CREATE TABLE p_domains.route_flags (
    workspace_id   TEXT        NOT NULL,
    environment_id TEXT        NOT NULL,
    resource_id    TEXT        NOT NULL,
    route          TEXT        NOT NULL,
    maintenance    BOOLEAN     NOT NULL,
    message        TEXT,
    set_by         TEXT        NOT NULL,
    set_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (resource_id, route)
);

CREATE INDEX route_flags_workspace ON p_domains.route_flags (workspace_id);
