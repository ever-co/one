-- Node identity (spec 025 / H04 decisions 8, 8a, 14).
--
-- `p_compute.node_ca`  one row per installation: the node CA (its key sealed) and One's command
--                      key (sealed), made on first use. `installation` is the name every node
--                      certificate's SAN carries.
-- servers.cert_serial  the node's current certificate (only that one links), cert_not_after its end.
-- servers.revoked_at   a revoked node never links or gets a certificate again (decision 8a).
-- servers.kind         gains `cluster-agent` (spec H07's in-cluster agent: same tokens, link and
--                      one-live-agent rule).
CREATE TABLE p_compute.node_ca (
    id            TEXT        PRIMARY KEY,
    cert_pem      TEXT        NOT NULL,
    key_sealed    TEXT        NOT NULL,
    sign_sealed   TEXT        NOT NULL,
    installation  TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE p_compute.servers
    ADD COLUMN cert_serial    TEXT,
    ADD COLUMN cert_not_after TIMESTAMPTZ,
    ADD COLUMN revoked_at     TIMESTAMPTZ;

ALTER TABLE p_compute.servers DROP CONSTRAINT IF EXISTS servers_kind_check;
ALTER TABLE p_compute.servers
    ADD CONSTRAINT servers_kind_check CHECK (kind IN ('byo', 'managed', 'cloud', 'cluster-agent'));
