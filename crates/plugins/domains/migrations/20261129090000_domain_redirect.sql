-- Spec 027 / H06 decision 7: a domain's `www`/apex setting. `to-www` sends every
-- request to the domain's name on to `www.<name>`, `to-apex` sends `www.<apex>` on to the apex, both
-- with a 308 and the same path and query; `none` serves the name as bound.
ALTER TABLE p_domains.domains
    ADD COLUMN IF NOT EXISTS redirect TEXT NOT NULL DEFAULT 'none'
        CONSTRAINT domains_redirect_mode CHECK (redirect IN ('none', 'to-www', 'to-apex'));
