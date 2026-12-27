-- Spec 027 / H06 decision 7: HSTS is opted in per domain. Its hosts, and the hosts
-- of a wildcard below it, answer `Strict-Transport-Security: max-age=31536000` on the nodes.
ALTER TABLE p_domains.domains ADD COLUMN IF NOT EXISTS hsts BOOLEAN NOT NULL DEFAULT false;
