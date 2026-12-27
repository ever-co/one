-- Spec 018: provisioner v1 — identity, readiness, hibernation, the reconciler and cost.
-- No secret is stored: certificates are recorded by serial, the Tailscale key and the volume key
-- never touch this database.

ALTER TABLE p_provisioner.machines
  ADD COLUMN tailnet_device_id text,
  ADD COLUMN tailnet_ip text,
  ADD COLUMN tailnet_tags text[] NOT NULL DEFAULT '{}',
  ADD COLUMN identity_serial text,
  ADD COLUMN identity_expires_at timestamptz,
  ADD COLUMN identity_issued_at timestamptz,
  -- The Idempotency-Key the identity was issued under: a retry with it re-issues (decision 3).
  ADD COLUMN identity_idem_key text,
  -- SHA-256 of the one-shot nonce of `:rotate-identity` (decision 7).
  ADD COLUMN rotate_nonce_hash text,
  ADD COLUMN ready_at timestamptz,
  ADD COLUMN volume_provider_id text,
  ADD COLUMN predecessor_machine_id text,
  -- `machine.hibernate_due` sent for the current stopped period (decision 11).
  ADD COLUMN hibernate_due_at timestamptz,
  -- The reconciler saw the server off while the row said running, and started it once (decision 14).
  ADD COLUMN off_restarted_at timestamptz,
  -- Cost accrual has counted the machine's time up to here (decision 15).
  ADD COLUMN accrued_until timestamptz;

-- PS §7.10: a batch's outcome event (`batch.ready` / `.partial` / `.failed`) is sent once.
ALTER TABLE p_provisioner.batches ADD COLUMN concluded_at timestamptz;

-- Every certificate issued to a machine, by serial (decision 2).
CREATE TABLE p_provisioner.identity_certs (
  serial text PRIMARY KEY,
  machine_id text NOT NULL,
  instance_id text NOT NULL,
  caller text NOT NULL,
  kind text NOT NULL CHECK (kind IN ('issue', 'renew')),
  issued_at timestamptz NOT NULL DEFAULT now(),
  not_after timestamptz NOT NULL,
  revoked_at timestamptz
);
CREATE INDEX identity_certs_machine ON p_provisioner.identity_certs (machine_id, issued_at);

-- One row per reconciler run (decision 14), with its counts.
CREATE TABLE p_provisioner.reconcile_runs (
  run_id text PRIMARY KEY,
  started_at timestamptz NOT NULL DEFAULT now(),
  finished_at timestamptz,
  targets integer NOT NULL DEFAULT 0,
  -- The installation's targets this run covered (two installations may share a database).
  target_ids text[] NOT NULL DEFAULT '{}',
  resources integer NOT NULL DEFAULT 0,
  machines integer NOT NULL DEFAULT 0,
  orphans integer NOT NULL DEFAULT 0,
  missing integer NOT NULL DEFAULT 0,
  powered_off integer NOT NULL DEFAULT 0,
  label_drift integer NOT NULL DEFAULT 0,
  image_drift integer NOT NULL DEFAULT 0,
  ready integer NOT NULL DEFAULT 0,
  hibernated integer NOT NULL DEFAULT 0,
  hibernate_due integer NOT NULL DEFAULT 0,
  errors jsonb NOT NULL DEFAULT '[]'
);

-- What a run found (staff's view: an orphan has no caller).
CREATE TABLE p_provisioner.reconcile_findings (
  id bigserial PRIMARY KEY,
  run_id text NOT NULL,
  kind text NOT NULL,
  target_id text NOT NULL,
  provider_id text,
  machine_id text,
  detail jsonb NOT NULL DEFAULT '{}',
  found_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX reconcile_findings_run ON p_provisioner.reconcile_findings (run_id);

-- PS §9.3 `machine_cost_hours`: what each machine cost per hour, by state and cost model.
CREATE TABLE p_provisioner.machine_cost_hours (
  hour_utc timestamptz NOT NULL,
  machine_id text NOT NULL,
  instance_id text NOT NULL,
  caller text NOT NULL,
  tenant_id text NOT NULL,
  client_id text,
  group_id text,
  labels jsonb NOT NULL DEFAULT '{}',
  managed boolean NOT NULL,
  mode text NOT NULL,
  target_id text NOT NULL,
  backend text NOT NULL,
  location text,
  running_s integer NOT NULL DEFAULT 0,
  stopped_s integer NOT NULL DEFAULT 0,
  hibernated_s integer NOT NULL DEFAULT 0,
  compute_eur numeric(14, 6) NOT NULL DEFAULT 0,
  volume_eur numeric(14, 6) NOT NULL DEFAULT 0,
  ipv4_eur numeric(14, 6) NOT NULL DEFAULT 0,
  traffic_eur numeric(14, 6) NOT NULL DEFAULT 0,
  cost_basis text NOT NULL,
  PRIMARY KEY (hour_utc, machine_id)
);
CREATE INDEX machine_cost_hours_tenant ON p_provisioner.machine_cost_hours (caller, tenant_id, hour_utc);
