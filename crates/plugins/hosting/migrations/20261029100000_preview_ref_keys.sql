-- Per-ref previews (D17, R151), step 2 of 2 (contract): the 3-column indexes step 1 built become
-- the primary keys. Every replica of step 1 already writes against them.
ALTER TABLE p_hosting.hosts DROP CONSTRAINT IF EXISTS hosts_pkey;
ALTER TABLE p_hosting.hosts ADD CONSTRAINT hosts_pkey PRIMARY KEY USING INDEX hosts_alias;
ALTER TABLE p_hosting.sites DROP CONSTRAINT IF EXISTS sites_pkey;
ALTER TABLE p_hosting.sites ADD CONSTRAINT sites_pkey PRIMARY KEY USING INDEX sites_alias;
