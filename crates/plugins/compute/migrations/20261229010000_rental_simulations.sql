-- The opt-in simulator has its own bounded journal. Nothing in this table
-- schedules a job, enrolls a machine or contributes to a customer's invoice.
CREATE TABLE p_compute.rental_simulations (
    workspace_id TEXT PRIMARY KEY,
    journal JSONB NOT NULL DEFAULT '{}'::jsonb
);
