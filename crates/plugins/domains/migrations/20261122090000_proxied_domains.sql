-- Spec 027 / H06 decisions 11 and 14a: where a domain points, and the
-- upstream-terminated mode per domain.
--
-- `pointing`  what the last verification found at the name's A/AAAA records: served, proxied,
--             elsewhere or none (NULL until checked, and always for a wildcard).
-- `tls_mode`  `acme` (ACME on the node, or a certificate One holds) or `upstream-terminated`
--             (TLS ends at a trusted proxy in front: HTTP on 80 from `trusted` only).
ALTER TABLE p_domains.domains
    ADD COLUMN pointing JSONB,
    ADD COLUMN tls_mode TEXT NOT NULL DEFAULT 'acme'
        CHECK (tls_mode IN ('acme', 'upstream-terminated')),
    ADD COLUMN trusted TEXT[] NOT NULL DEFAULT '{}',
    ADD CONSTRAINT domains_trusted
        CHECK ((tls_mode = 'upstream-terminated') = (cardinality(trusted) > 0));
