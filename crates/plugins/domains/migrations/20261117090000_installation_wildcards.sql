-- Spec 027 / H06 decision 10b: the installation's wildcard certificates for
-- its generated zones (`*.<prod zone>`, `*.<nonprod zone>`), issued by One by DNS-01 through the
-- installation's own DNS connection and served only on platform nodes (A-H06-13). They belong to
-- no workspace: their orders and certificates have none, and a certificate without one is the
-- installation's (`installation-wildcard`, trust scope `installation`) and nothing else.
ALTER TABLE p_domains.certificates
    ALTER COLUMN workspace_id DROP NOT NULL,
    ADD CONSTRAINT certificates_installation
        CHECK ((workspace_id IS NULL) = (trust_scope = 'installation')
               AND (trust_scope = 'installation') = (source = 'installation-wildcard'));

DROP INDEX p_domains.certificates_workspace_host_source;
CREATE UNIQUE INDEX certificates_workspace_host_source
    ON p_domains.certificates (workspace_id, host, source) NULLS NOT DISTINCT;

ALTER TABLE p_domains.acme_orders
    ALTER COLUMN workspace_id DROP NOT NULL;

DROP INDEX p_domains.acme_orders_workspace_host;
CREATE UNIQUE INDEX acme_orders_workspace_host
    ON p_domains.acme_orders (workspace_id, host) NULLS NOT DISTINCT;
