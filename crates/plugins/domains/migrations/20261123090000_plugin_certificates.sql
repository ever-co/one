-- Spec 027 / H06: a certificate a plugin puts for the host of a resource it manages
-- (source `plugin`; H14's private-CA leaves). Held by that plugin (`plugin`), which alone replaces
-- or withdraws it; written only into that resource's process files that ask for the host
-- (`resource_id`, decision 10c), never served on a route. One per workspace and host, as for the
-- other sources.
ALTER TABLE p_domains.certificates DROP CONSTRAINT IF EXISTS certificates_source_check;
ALTER TABLE p_domains.certificates ADD CONSTRAINT certificates_source_check
    CHECK (source IN ('node-acme', 'one-dns01', 'installation-wildcard', 'uploaded', 'plugin'));

ALTER TABLE p_domains.certificates
    ADD COLUMN IF NOT EXISTS plugin TEXT,
    ADD COLUMN IF NOT EXISTS resource_id TEXT;

ALTER TABLE p_domains.certificates DROP CONSTRAINT IF EXISTS certificates_plugin;
ALTER TABLE p_domains.certificates ADD CONSTRAINT certificates_plugin
    CHECK ((source = 'plugin') = (plugin IS NOT NULL)
           AND (plugin IS NULL) = (resource_id IS NULL));
