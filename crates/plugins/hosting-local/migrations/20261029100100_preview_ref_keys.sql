-- Per-ref previews (D17, R151), step 2 of 2 (contract): as in `hosting`.
ALTER TABLE p_hosting_local.hosts DROP CONSTRAINT IF EXISTS hosts_pkey;
ALTER TABLE p_hosting_local.hosts ADD CONSTRAINT hosts_pkey PRIMARY KEY USING INDEX hosts_alias;
ALTER TABLE p_hosting_local.sites DROP CONSTRAINT IF EXISTS sites_pkey;
ALTER TABLE p_hosting_local.sites ADD CONSTRAINT sites_pkey PRIMARY KEY USING INDEX sites_alias;
