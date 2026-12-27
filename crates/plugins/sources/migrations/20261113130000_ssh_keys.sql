-- Git over SSH (spec 029 / H08 decisions 12-13): the server's host key as it was pinned (the
-- OpenSSH line, so builders get a `known_hosts` entry; `host_key_fingerprint` is its SHA-256),
-- and the public half of the key the platform generated for an `ssh_key` connection (shown to
-- add to the server; the private half is sealed in `credential_sealed`). Neither is a secret.
ALTER TABLE p_sources.connections ADD COLUMN IF NOT EXISTS host_key TEXT;
ALTER TABLE p_sources.connections ADD COLUMN IF NOT EXISTS public_key TEXT;
