-- spec 082 / H61: failed proofs are counted per address and
-- hook, so ten failures against one hook block that address's failing calls to that hook only, and
-- a call whose proof holds is never blocked. An id no hook has counts against the address alone
-- (`hook_id` empty), as every row written before this migration does. The address is still kept as
-- its SHA-256 only: a pseudonym, not anonymous (an IPv4 address is found again from its hash by
-- trying them all), forgotten an hour after it last failed.
ALTER TABLE p_flows.hook_failures ADD COLUMN IF NOT EXISTS hook_id TEXT NOT NULL DEFAULT '';
ALTER TABLE p_flows.hook_failures DROP CONSTRAINT IF EXISTS hook_failures_pkey;
ALTER TABLE p_flows.hook_failures ADD CONSTRAINT hook_failures_pkey PRIMARY KEY (addr_hash, hook_id);
