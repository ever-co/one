-- One immutable simulated delivery receipt per workspace and order.
-- The worker can recover the original start after losing an acknowledgement.
CREATE TABLE p_compute.rental_placements (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    started_us BIGINT NOT NULL CHECK (started_us > 0),
    PRIMARY KEY (workspace_id, operation_id)
);
