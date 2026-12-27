-- Webhook deliveries seen (spec 029 / H08 decision 19): a redelivery is acknowledged once. Keyed
-- by `<hook id>:<X-Request-UUID>:<change index>` (one push delivery carries several ref changes,
-- each an event of its own); pruned after the host's retry window. The hooks themselves and their
-- secrets are the `sources` plugin's (this provider keeps no connection).
CREATE TABLE IF NOT EXISTS p_vcs_bitbucket.deliveries (
    delivery_id TEXT        PRIMARY KEY,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS deliveries_received ON p_vcs_bitbucket.deliveries (received_at);
