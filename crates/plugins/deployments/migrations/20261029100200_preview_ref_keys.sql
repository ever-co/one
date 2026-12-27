-- Per-ref previews (D17, R151), step 2 of 2 (contract): a pointer is per environment and ref.
ALTER TABLE p_deployments.pointers DROP CONSTRAINT IF EXISTS pointers_pkey;
ALTER TABLE p_deployments.pointers ADD CONSTRAINT pointers_pkey PRIMARY KEY USING INDEX pointers_alias;
