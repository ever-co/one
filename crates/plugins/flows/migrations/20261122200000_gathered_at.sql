-- spec 082 / H61: when a gathered delivery was kept, on the
-- engine's clock, so it is forgotten after the deliveries' week (`p_flows.deliveries.at`) and the
-- table does not only grow. A row kept before this column existed counts from now.
ALTER TABLE p_flows.gathered_deliveries ADD COLUMN IF NOT EXISTS at TIMESTAMPTZ NOT NULL DEFAULT now();
CREATE INDEX IF NOT EXISTS gathered_deliveries_at ON p_flows.gathered_deliveries (at);
