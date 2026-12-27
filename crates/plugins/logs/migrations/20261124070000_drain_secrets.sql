-- A drain's secret config fields (spec 037 / H16): the HTTP drain's signing secret, an OTLP
-- header. Sealed by the logs plugin (`logs-drains:{id}`), never stored in `config`, never shown.
ALTER TABLE p_logs.drains ADD COLUMN IF NOT EXISTS secrets_sealed TEXT;
