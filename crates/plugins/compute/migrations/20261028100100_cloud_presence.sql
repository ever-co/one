-- Until when a connected cloud has been reported to billing as under management (spec 013): the
-- meter job reports each connected cloud once an hour, so billing can charge its control plane.
ALTER TABLE p_compute.clouds ADD COLUMN IF NOT EXISTS managed_until TIMESTAMPTZ;
