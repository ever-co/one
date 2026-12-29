-- Spec 088 / H67, T16: since when a gateway is late, that is, a document signed for it that it did
-- not say was in force within 30 seconds of being told (the program `app-gateway.publish`). Cleared
-- when it says the newest one is.
ALTER TABLE p_app_gateway.gateways ADD COLUMN IF NOT EXISTS late_since TIMESTAMPTZ;
