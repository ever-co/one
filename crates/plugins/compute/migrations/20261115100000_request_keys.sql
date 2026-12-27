-- A server created through the action `compute.servers.create` with a request key (spec 081):
-- the same key answers the same server, without its token, while it lives.
--
-- servers.request_key          the caller's key (null: none given, as on the REST route).
-- servers.request_fingerprint  what the key was used for (the creation's input, hashed), so a
--                              key used again for another server is refused.
ALTER TABLE p_compute.servers
    ADD COLUMN request_key TEXT,
    ADD COLUMN request_fingerprint TEXT;

CREATE UNIQUE INDEX servers_request_key
    ON p_compute.servers (workspace_id, request_key)
    WHERE request_key IS NOT NULL AND deleted_at IS NULL;
