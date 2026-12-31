-- H67 / H68. Persist the exact reviewed publication with the signed policy
-- so a restarted controller can check the gateway without a second switch.
ALTER TABLE p_app_gateway.apps ADD COLUMN IF NOT EXISTS release_pin TEXT;
CREATE TABLE IF NOT EXISTS p_app_gateway.publications (
    release_pin TEXT PRIMARY KEY,
    gateway_id TEXT NOT NULL REFERENCES p_app_gateway.gateways(id),
    app_id TEXT NOT NULL,
    environment TEXT NOT NULL,
    version BIGINT NOT NULL CHECK (version > 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
